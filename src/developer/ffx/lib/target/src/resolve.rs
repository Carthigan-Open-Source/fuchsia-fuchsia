// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::info;
use addr::{TargetAddr, TargetIpAddr};
use anyhow::Result;
use discovery::query::TargetInfoQuery;
use discovery::{Discovery, DiscoveryBuilder, DiscoverySources, TargetEvent, TargetHandle};
use fdomain_fuchsia_developer_remotecontrol::IdentifyHostResponse;
use ffx_command_error::user_error;
use ffx_config::{EnvironmentContext, TryFromEnvContext, keys};
use ffx_diagnostics_analytics::ResultExt;
use ffx_diagnostics_formatting::TargetInfoQueryExt;
use fuchsia_async::TimeoutExt;
use futures::future::{BoxFuture, LocalBoxFuture};
use futures::{FutureExt, Stream, StreamExt, pin_mut};
use std::fmt::{Debug, Display};
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use target_errors::{FfxTargetError, OpenTargetError, TargetSource};
use tokio::sync::Mutex;

use crate::analytics::PointOfFailure;
use crate::connection::Connection;
use crate::ssh_connector::SshConnector;
use crate::uart_connector::UartConnector;
use crate::usb_connector::{UsbConnector, try_daemon_autostart};
use crate::vsock_connector::VSockConnector;
use crate::{TargetInfo, get_target_specifier_with_source, target_source_for_query};

const CONFIG_TARGET_SSH_TIMEOUT: &str = "target.host_pipe_ssh_timeout";
const SHARED_DATA_CONFIG_KEY: &str = "shared_data";

const TARGET_DEFAULT_PORT: u16 = 22;
const DEFAULT_SSH_TIMEOUT_MS: u64 = 10000;
// LINT.IfChange
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
// LINT.ThenChange(//src/developer/ffx/data/config.json, //src/developer/ffx/docs/configuration.md)
// Upper bound chosen to avoid `std::time::Instant` overflow in host timers and to stay within
// OpenSSH's signed 32-bit `ConnectTimeout` limit.
const MAX_CONNECT_TIMEOUT_SECS: u64 = i32::MAX as u64;

/// Returns the per-attempt target connection deadline (`target.connect_timeout_secs`), falling back
/// to [`DEFAULT_CONNECT_TIMEOUT_SECS`] when unset (including under `ffx --strict`) or invalid.
pub(crate) fn target_connect_timeout(context: &EnvironmentContext) -> Duration {
    let default = Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS);
    match context.get::<f64, _>(keys::TARGET_CONNECT_TIMEOUT_SECS) {
        Ok(secs) => {
            if secs > 0.0
                && secs <= MAX_CONNECT_TIMEOUT_SECS as f64
                && let Ok(duration) = Duration::try_from_secs_f64(secs)
                && std::time::Instant::now().checked_add(duration).is_some()
            {
                duration
            } else {
                log::warn!(
                    "Invalid '{}' value {secs}; must be in (0, {MAX_CONNECT_TIMEOUT_SECS}]; \
                     using default of {DEFAULT_CONNECT_TIMEOUT_SECS}s",
                    keys::TARGET_CONNECT_TIMEOUT_SECS,
                );
                default
            }
        }
        Err(ffx_config::ConfigError::KeyNotFound | ffx_config::ConfigError::NoValueSet(_)) => {
            default
        }
        Err(err) => {
            log::warn!(
                "Failed to read '{}': {err}; using default of {DEFAULT_CONNECT_TIMEOUT_SECS}s",
                keys::TARGET_CONNECT_TIMEOUT_SECS,
            );
            default
        }
    }
}

#[cfg(test)]
use {mockall::mock, mockall::predicate::*};

fn replace_default_port(sa: SocketAddr) -> SocketAddr {
    let mut sa = sa;
    if sa.port() == 0 {
        sa.set_port(TARGET_DEFAULT_PORT);
    }
    sa
}

fn target_error_to_analytics<'a>(
    err: &'a FfxTargetError,
    discovery_sources: DiscoverySources,
) -> Option<crate::analytics::PointOfFailure<'a>> {
    match err {
        FfxTargetError::OpenTargetError {
            err: OpenTargetError::TargetNotFound, target, ..
        } => Some(crate::analytics::PointOfFailure::NoMatchingTargets {
            query: target.as_ref().map(|s| {
                TargetInfoQuery::try_from(s.clone())
                    .map(|q| q.to_analytics_tag())
                    .unwrap_or_else(|_| "invalid".to_owned())
            }),
            discovery_sources,
        }),
        FfxTargetError::OpenTargetError {
            err: OpenTargetError::QueryAmbiguous, target, ..
        } => Some(crate::analytics::PointOfFailure::TooManyMatchingTargets {
            query: target.as_ref().map(|s| {
                TargetInfoQuery::try_from(s.clone())
                    .map(|q| q.to_analytics_tag())
                    .unwrap_or_else(|_| "invalid".to_owned())
            }),
            discovery_sources,
        }),
        _ => None,
    }
}

pub(crate) fn expect_single_target<T>(
    query: &TargetInfoQuery,
    targets: Vec<T>,
    source: Option<TargetSource>,
) -> Result<T, FfxTargetError>
where
    T: Display,
{
    match targets.len() {
        0 => Err(FfxTargetError::OpenTargetError {
            err: OpenTargetError::TargetNotFound,
            target: Some(query.into()),
            targets: vec![],
            target_source: source,
        })
        .into(),
        1 => Ok(targets.into_iter().next().unwrap()),
        _ => Err(FfxTargetError::OpenTargetError {
            err: OpenTargetError::QueryAmbiguous,
            target: Some(query.into()),
            targets: targets.iter().map(|f| format!("{}", f)).collect(),
            target_source: source,
        })
        .into(),
    }
}

pub(crate) fn non_default_serial(serial: Option<&str>) -> Option<&str> {
    serial.filter(|s| !s.is_empty() && *s != DEFAULT_SERIAL_NUMBER)
}

/// Borrows the non-default serial number directly from a discovered [`TargetHandle`] without
/// cloning its addresses or nodename.
fn handle_serial(handle: &TargetHandle) -> Option<&str> {
    let raw = match &handle.state {
        discovery::TargetState::Product { serial, .. } => serial.as_deref(),
        discovery::TargetState::Fastboot(fb) => Some(fb.serial_number.as_str()),
        discovery::TargetState::Unknown | discovery::TargetState::Zedboot => None,
    };
    non_default_serial(raw)
}

/// Pre-discovery agent target ownership gate: validates explicit `id:<serial>` / `serial:<serial>`
/// queries before discovery and rejects direct IP/transport specifiers (which bypass discovery).
fn verify_query_pre_discovery(
    env: &EnvironmentContext,
    query: &TargetInfoQuery,
) -> std::result::Result<(), ffx_agent::AgentLockError> {
    match query {
        TargetInfoQuery::Id(serial) => {
            let valid = non_default_serial(Some(serial.as_str()));
            let display = String::from(query);
            ffx_agent::enforce_target_serial_ownership(env, valid, Some(&display))
        }
        _ if query.get_target_addr().is_some() => {
            let spec = String::from(query);
            ffx_agent::enforce_target_serial_ownership(env, None, Some(&spec))
        }
        _ => Ok(()),
    }
}

/// Post-resolution agent target ownership gate for a resolved [`Resolution`].
fn verify_resolution_ownership(
    env: &EnvironmentContext,
    resolution: &Resolution,
    query: &TargetInfoQuery,
) -> std::result::Result<(), ffx_agent::AgentLockError> {
    let display = resolution
        .discovered
        .as_ref()
        .and_then(|h| h.node_name.as_deref())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| Option::<String>::from(query.clone()));
    ffx_agent::enforce_target_serial_ownership(
        env,
        resolution.resolved_serial.as_deref(),
        display.as_deref(),
    )
}

/// Post-discovery agent target ownership gate for a discovered [`TargetHandle`].
fn verify_handle_ownership(
    env: &EnvironmentContext,
    handle: &TargetHandle,
    query: &TargetInfoQuery,
) -> std::result::Result<(), ffx_agent::AgentLockError> {
    let serial = handle_serial(handle);
    let display = handle
        .node_name
        .as_deref()
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or_else(|| Option::<String>::from(query.clone()));
    ffx_agent::enforce_target_serial_ownership(env, serial, display.as_deref())
}

/// Discover a target; useful when we don't necessarily want to make a connection,
/// but we _do_ want to get the information available when discovering (TargetState,
/// etc).
///
/// Enforces `agent.target_ownership` against the target's serial number.
pub async fn discover_single_default_target(
    ctx: &EnvironmentContext,
) -> std::result::Result<TargetHandle, crate::FfxTargetCrateError> {
    discover_single_default_target_with(ctx, |query| get_discovered_targets(query, true, true, ctx))
        .await
}

async fn discover_single_default_target_with<F, Fut>(
    ctx: &EnvironmentContext,
    discover: F,
) -> std::result::Result<TargetHandle, crate::FfxTargetCrateError>
where
    F: FnOnce(TargetInfoQuery) -> Fut,
    Fut: Future<Output = std::result::Result<Vec<TargetHandle>, crate::FfxTargetCrateError>>,
{
    let (query_s, source) = get_target_specifier_with_source(ctx)?;
    let query = TargetInfoQuery::try_from(query_s)?;
    verify_query_pre_discovery(ctx, &query)?;

    let registry_handles = if ctx.is_strict() && is_strict_registry_only_query(&query) {
        lookup_registered_target_handles(&query, ctx, source.clone())?
    } else {
        None
    };
    let (handles, analytics_sources) = match registry_handles {
        Some(handles) => (handles, DiscoverySources::empty()),
        None => (discover(query.clone()).await?, DiscoverySources::all()),
    };
    let res = expect_single_target(&query, handles, source)
        .or_else_maybe_analytics(|e| {
            target_error_to_analytics(e, analytics_sources).map(Into::into)
        })
        .await?;
    verify_handle_ownership(ctx, &res, &query)?;
    Ok(res)
}

/// A trait for resolving target queries into concrete target information.
///
/// This trait provides an abstraction over the process of finding a target
/// based on a user-provided specifier, which could be a nodename, a serial
/// number, an IP address, or other forms of target identification.
///
/// Implementors of this trait are responsible for searching for targets,
/// handling ambiguity, and returning a `Resolution` object that can be used
/// to connect to the target.
pub trait TargetResolver {
    /// Gets a set of handles from the resolver's sources that match the query
    fn discovered_targets(
        &self,
        query: TargetInfoQuery,
    ) -> impl Future<Output = Result<Vec<TargetHandle>>>;

    /// Attempts to resolve a target by name from a manually configured list.
    ///
    /// This method is used to check for targets that have been explicitly
    /// defined by the user, outside of the standard discovery mechanisms.
    fn try_resolve_manual_target(
        &self,
        name: &str,
        ctx: &EnvironmentContext,
    ) -> impl Future<Output = Result<Option<Resolution>>>;

    /// Resolves a target specifier into a `Resolution` containing a connectable address.
    ///
    /// This is a high-level method that should handle various query types and
    /// ensure that a single, unambiguous target is found. It is an error if the query
    /// does not resolve to exactly one target.
    fn resolve_target_address(
        &self,
        target_spec: &TargetInfoQuery,
        use_cache: bool,
        ctx: &EnvironmentContext,
        source: Option<TargetSource>,
    ) -> impl Future<Output = Result<Resolution, FfxTargetError>> {
        async move {
            if let Some(target_addr) = target_spec.get_target_addr() {
                let query_tag = target_spec.to_analytics_tag();
                emit_cache_event("explicit_addr", &query_tag).await;
                return Ok(Resolution::from_target(target_addr.into()));
            }
            let res = self.resolve_single_target(target_spec, use_cache, ctx, source).await?;
            let target_spec_info: String = target_spec.into();
            log::debug!("resolved target spec {target_spec_info} to address {:?}", res.addr());
            Ok(res)
        }
    }

    /// Resolves a target specifier to a single `Resolution`.
    ///
    /// This method orchestrates the discovery process, including checking
    /// manual targets. We return a Resolution because checking manual
    /// targets involves talking to them, so we want to take advantage of
    /// that to preserve the full Resolution state.
    fn discover_matching_targets(
        &self,
        target_spec: &TargetInfoQuery,
        env_context: &EnvironmentContext,
        source: Option<TargetSource>,
    ) -> impl Future<Output = Result<Vec<Resolution>, FfxTargetError>> {
        async move {
            let handles_fut = self.discovered_targets(target_spec.clone()).fuse();
            pin_mut!(handles_fut);
            let mut discovered: Option<Vec<TargetHandle>> = None;

            // If the query is not specified, we won't even bother with trying to resolve a manual target.
            if let TargetInfoQuery::NodenameOrId(s) | TargetInfoQuery::Nodename(s) = &target_spec
                && !s.is_empty()
            {
                // We want to query both the manual targets and the discoverable handles concurrently.
                let manual_target_fut = self.try_resolve_manual_target(s, env_context).fuse();
                pin_mut!(manual_target_fut);
                futures::select! {
                    mtr = &mut manual_target_fut => match mtr {
                        Err(e) => {
                            log::debug!("Failed to resolve target {s} as manual target: {e:?}");
                            // Keep going, waiting for the discovery to complete
                        }
                        Ok(Some(res)) => return Ok(vec![res]), // We found a manual target, so we're done
                        _ => (), // No manual target with this name
                    },
                    handles_res = handles_fut => match handles_res {
                        Ok(r) => {
                            if r.is_empty() {
                                match manual_target_fut.await {
                                    Err(e) => {
                                        log::debug!(
                                            "Failed to resolve target {s} as manual target: {e:?}"
                                        );
                                    }
                                    Ok(Some(res)) => return Ok(vec![res]),
                                    Ok(None) => (),
                                }
                            }
                            discovered = Some(r);
                        }
                        Err(e) => {
                            log::warn!("Target discovery failed: {e:?}");
                            return Err(FfxTargetError::OpenTargetError {
                                err: OpenTargetError::FailedDiscovery,
                                target: Some(target_spec.into()),
                                targets: vec![],
                                target_source: source.clone(),
                            })
                        },
                    },
                }
            }

            // If we haven't gotten a result yet (because the query wasn't
            // NodenameOrId, or because the manual-target query completed
            // without finding a target), get it now.
            let discovered = match discovered {
                Some(targets) => targets,
                None => handles_fut.await.map_err(|e| {
                    log::warn!("Target discovery failed: {e:?}");
                    FfxTargetError::OpenTargetError {
                        err: OpenTargetError::FailedDiscovery,
                        target: Some(target_spec.into()),
                        targets: vec![],
                        target_source: source.clone(),
                    }
                })?,
            };
            discovered
                .into_iter()
                .map(|th| {
                    Resolution::from_target_handle(th).map_err(|e| {
                        log::warn!("Conversion to Resolution failed: {e:?}");
                        FfxTargetError::OpenTargetError {
                            err: OpenTargetError::FailedDiscovery,
                            target: Some(target_spec.into()),
                            targets: vec![],
                            target_source: source.clone(),
                        }
                    })
                })
                .collect()
        }
    }

    /// Resolves a target specifier to a single `Resolution`.
    ///
    /// Note: Explicit address specifiers (`-t <addr>`) are short-circuited in
    /// `resolve_target_address()` before this method is called.
    ///
    /// In strict mode, symbolic queries (`id:<serial>`, `name:<nodename>`, or `<nodename>`)
    /// resolve from the registered targets file (`target.registered_targets`, defaulting to
    /// `$SHARED_DATA/targets.json`) without consulting the interactive cache or performing
    /// active discovery. When no registry is configured or present, `name:<nodename>` always fails
    /// instead, while `id:` and internal callers using other variants (such as `NodenameOrId` in
    /// `ffx emu start`) retain the existing transitional fallback to discovery.
    ///
    /// In non-strict mode, it tries the discovery cache (when `use_cache` is true) and falls
    /// back to active discovery (`discover_matching_targets()`).
    fn resolve_single_target(
        &self,
        target_spec: &TargetInfoQuery,
        use_cache: bool,
        env_context: &EnvironmentContext,
        source: Option<TargetSource>,
    ) -> impl Future<Output = Result<Resolution, FfxTargetError>> {
        async move {
            let cached = if env_context.is_strict() {
                lookup_registered_targets(target_spec, env_context, source.clone())?
            } else {
                lookup_discovery_cache(target_spec, use_cache, env_context).await
            };
            let (resolutions, analytics_sources) = match cached {
                Some(resolutions) => (
                    resolutions,
                    if env_context.is_strict() {
                        DiscoverySources::empty()
                    } else {
                        DiscoverySources::all()
                    },
                ),
                None => (
                    self.discover_matching_targets(target_spec, env_context, source.clone())
                        .await?,
                    DiscoverySources::all(),
                ),
            };

            let mut resolution = expect_single_target(target_spec, resolutions, source)
                .or_else_maybe_analytics(|e| {
                    target_error_to_analytics(e, analytics_sources).map(Into::into)
                })
                .await?;
            if resolution.expected_query.is_none() {
                let desc = resolution.discovered.as_ref().map(discovery::Description::from);
                let (expected_query, expected_serial) = expected_identity_for_match(
                    target_spec,
                    desc.as_ref().and_then(|d| d.nodename.as_deref()),
                    desc.as_ref().and_then(|d| d.serial.as_deref()),
                );
                resolution.expected_query = expected_query;
                resolution.expected_serial = expected_serial;
            }
            Ok(resolution)
        }
    }
}

// Computes the expected identity for a resolved target:
// - Narrows an unannotated `NodenameOrId(s)` query to `Id(s)` when the resolved target matched `s`
//   by serial number rather than nodename, so `identity_matches` treats an absent system serial as
//   consistent instead of rejecting the target's different nodename.
// - Retains an authoritative `serial` from the discovered/cached target when a `Nodename` query
//   resolved or a `NodenameOrId(s)` query matched `nodename`, so `identity_matches` accepts
//   targets whose host-side advertised name differs from the guest's runtime nodename (such as
//   GCE instances) provided their serial matches.
fn expected_identity_for_match(
    query: &TargetInfoQuery,
    nodename: Option<&str>,
    serial: Option<&str>,
) -> (Option<TargetInfoQuery>, Option<String>) {
    let authoritative_serial = || non_default_serial(serial).map(str::to_owned);
    match query {
        TargetInfoQuery::Id(_) => (Some(query.clone()), None),
        TargetInfoQuery::Nodename(s) => (
            Some(query.clone()),
            (nodename == Some(s.as_str())).then(authoritative_serial).flatten(),
        ),
        TargetInfoQuery::NodenameOrId(s) => {
            if nodename != Some(s.as_str()) && serial == Some(s.as_str()) {
                (Some(TargetInfoQuery::Id(s.clone())), None)
            } else {
                let expected_serial =
                    (nodename == Some(s.as_str())).then(authoritative_serial).flatten();
                (Some(query.clone()), expected_serial)
            }
        }
        _ => (None, None),
    }
}

// Filters a list of TargetInfo entries against a TargetInfoQuery and converts matches to Resolutions.
fn match_target_infos_to_resolutions(
    targets: Vec<TargetInfo>,
    target_spec: &TargetInfoQuery,
) -> Vec<Resolution> {
    targets
        .into_iter()
        .filter(|ti| ti.match_query(target_spec))
        .filter_map(|ti| {
            let mut res = ResolutionTarget::from_target_info(&ti).map(Resolution::from_target)?;
            let (expected_query, expected_serial) = expected_identity_for_match(
                target_spec,
                ti.nodename.as_deref(),
                ti.serial_number.as_deref(),
            );
            res.expected_query = expected_query;
            res.expected_serial = expected_serial;
            res.resolved_serial =
                non_default_serial(ti.serial_number.as_deref()).map(str::to_owned);
            Some(res)
        })
        .collect()
}

// Returns whether `query` must resolve exclusively from the target registry in strict mode
// (never falling back to active discovery when the registry is missing or unconfigured).
// Scoped to `TargetInfoQuery::Nodename` so internal callers that construct bare `NodenameOrId`
// queries under `--strict` (such as `ffx emu start` polling a newly launched emulator before any
// registry exists) keep their existing fallback. CLI `--strict` already rejects bare
// `NodenameOrId` and unset targets upfront via `VALID_STRICT_PREFIXES`.
pub(crate) fn is_strict_registry_only_query(query: &TargetInfoQuery) -> bool {
    matches!(query, TargetInfoQuery::Nodename(_))
}

fn no_target_registry_error(
    target_spec: &TargetInfoQuery,
    source: Option<TargetSource>,
) -> FfxTargetError {
    FfxTargetError::OpenTargetError {
        err: OpenTargetError::NoTargetRegistry,
        target: Some(target_spec.into()),
        targets: vec![],
        target_source: source,
    }
}

// Loads all records from `target.registered_targets` (defaulting to `$SHARED_DATA/targets.json`).
// Returning `Ok(None)` tells callers to fall back to active discovery. For `name:<nodename>`
// (`TargetInfoQuery::Nodename`), return `OpenTargetError::NoTargetRegistry` instead so callers
// fail immediately rather than running active discovery or retrying until timeout. Other query
// variants (including `Id` and internal `NodenameOrId` callers such as `ffx emu start`) retain the
// existing transitional `Ok(None)` fallback when the registry is unconfigured or missing; CLI
// `--strict` rejects bare `NodenameOrId` upfront via `VALID_STRICT_PREFIXES`.
// TODO(b/571246542): Stop returning `Ok(None)` once `botanist` (`force_ffx_usb`) and internal
// strict callers populate `targets.json`.
fn lookup_registered_target_infos(
    target_spec: &TargetInfoQuery,
    env_context: &EnvironmentContext,
    source: Option<TargetSource>,
) -> Result<Option<Vec<TargetInfo>>, FfxTargetError> {
    match crate::registry::registered_targets(env_context) {
        Ok(Some((_path, targets))) => Ok(Some(targets)),
        Ok(None) if is_strict_registry_only_query(target_spec) => {
            Err(no_target_registry_error(target_spec, source))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            log::warn!("Loading registered targets failed: {e:?}");
            Ok(Some(Vec::new()))
        }
    }
}

pub(crate) fn lookup_registered_target_handles(
    target_spec: &TargetInfoQuery,
    env_context: &EnvironmentContext,
    source: Option<TargetSource>,
) -> Result<Option<Vec<TargetHandle>>, FfxTargetError> {
    Ok(lookup_registered_target_infos(target_spec, env_context, source)?.map(|targets| {
        targets
            .into_iter()
            .filter(|ti| ti.match_query(target_spec))
            .filter_map(TargetInfo::into_product_target_handle)
            .collect()
    }))
}

fn lookup_registered_targets(
    target_spec: &TargetInfoQuery,
    env_context: &EnvironmentContext,
    source: Option<TargetSource>,
) -> Result<Option<Vec<Resolution>>, FfxTargetError> {
    Ok(lookup_registered_target_infos(target_spec, env_context, source)?
        .map(|targets| match_target_infos_to_resolutions(targets, target_spec)))
}

// Looks up `target_spec` in the non-strict discovery cache when `use_cache` is true.
async fn lookup_discovery_cache(
    target_spec: &TargetInfoQuery,
    use_cache: bool,
    env_context: &EnvironmentContext,
) -> Option<Vec<Resolution>> {
    let query_tag = target_spec.to_analytics_tag();
    if !use_cache {
        emit_cache_event("cache_disabled", &query_tag).await;
        return None;
    }
    let Some(cache_file) = crate::cache::get_discovery_cache_file(env_context) else {
        emit_cache_event("no_cache_file", &query_tag).await;
        return None;
    };
    match crate::cache::Cache::load(&cache_file) {
        Ok(cache) => {
            let resolutions = match_target_infos_to_resolutions(cache.targets, target_spec);
            for r in &resolutions {
                r.from_cache.store(true, Ordering::Relaxed);
            }
            let status = if resolutions.is_empty() { "cache_miss" } else { "cache_hit" };
            emit_cache_event(status, &query_tag).await;
            (!resolutions.is_empty()).then_some(resolutions)
        }
        Err(crate::cache::CacheError::Store(err)) if err.is_not_found() => {
            emit_cache_event("no_cache_file", &query_tag).await;
            None
        }
        Err(crate::cache::CacheError::Expired(_)) => {
            emit_cache_event("cache_expired", &query_tag).await;
            None
        }
        Err(e) => {
            emit_cache_event("cache_invalid", &query_tag).await;
            log::warn!("Cache loading failed: {e:?}");
            None
        }
    }
}

#[cfg(test)]
mock! {
    TargetResolver{}
    impl TargetResolver for TargetResolver {
        async fn discovered_targets(
            &self,
            query: TargetInfoQuery,
        ) -> Result<Vec<TargetHandle>>;

        async fn try_resolve_manual_target(
            &self,
            name: &str,
            ctx: &EnvironmentContext,
        ) -> Result<Option<Resolution>>;
    }
}

pub const DEFAULT_USB_ENABLED: bool = true;
pub const DEFAULT_NETWORK_ENABLED: bool = true;
pub const DEFAULT_VSOCK_ENABLED: bool = false;
pub const DEFAULT_UART_DISCOVERY_ENABLED: bool = false;
pub const DEFAULT_UART_CONNECTION_ENABLED: bool = true;

/// Effective transport enablement flags read from `connectivity.enable_*` config keys.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TransportConfig {
    pub usb: bool,
    pub network: bool,
    pub vsock: bool,
    uart: Option<bool>,
}

impl TransportConfig {
    pub fn from_context(ctx: &EnvironmentContext) -> Self {
        Self {
            usb: ctx.get(keys::USB_ENABLED).unwrap_or(DEFAULT_USB_ENABLED),
            network: ctx.get(keys::NETWORK_ENABLED).unwrap_or(DEFAULT_NETWORK_ENABLED),
            vsock: ctx.get(keys::VSOCK_ENABLED).unwrap_or(DEFAULT_VSOCK_ENABLED),
            uart: ctx.get::<bool, _>(keys::UART_ENABLED).ok(),
        }
    }

    pub fn uart_discovery_enabled(&self) -> bool {
        self.uart.unwrap_or(DEFAULT_UART_DISCOVERY_ENABLED)
    }

    pub fn uart_connection_enabled(&self) -> bool {
        self.uart.unwrap_or(DEFAULT_UART_CONNECTION_ENABLED)
    }

    pub fn disabled_key_for(&self, addr: &TargetAddr) -> Option<&'static str> {
        match addr {
            TargetAddr::UsbCtx(_) if !self.usb => Some(keys::USB_ENABLED),
            TargetAddr::Net(_) if !self.network => Some(keys::NETWORK_ENABLED),
            TargetAddr::VSockCtx(_) if !self.vsock => Some(keys::VSOCK_ENABLED),
            TargetAddr::Uart(_) if !self.uart_connection_enabled() => Some(keys::UART_ENABLED),
            _ => None,
        }
    }

    /// Removes discovery sources disabled by `connectivity.enable_*` settings.
    ///
    /// UART discovery defaults to `false` for general queries, while explicit `uart:...` queries
    /// remain enabled unless `connectivity.enable_uart` is explicitly `false`.
    pub fn filter_discovery_sources(
        &self,
        mut sources: DiscoverySources,
        query: &TargetInfoQuery,
    ) -> DiscoverySources {
        if !self.usb {
            sources.remove(DiscoverySources::USB_VSOCK | DiscoverySources::USB_FASTBOOT);
        }
        if !self.network {
            sources.remove(
                DiscoverySources::MDNS
                    | DiscoverySources::FASTBOOT_FILE
                    | DiscoverySources::MANUAL
                    | DiscoverySources::GCE,
            );
        }
        let uart_enabled = match query {
            TargetInfoQuery::Uart(_) => self.uart_connection_enabled(),
            _ => self.uart_discovery_enabled(),
        };
        if !uart_enabled {
            sources.remove(DiscoverySources::UART);
        }
        sources
    }
}

/// Discovery source paths resolved from config for the active [`DiscoverySources`].
#[derive(Clone, Debug, Default)]
pub struct DiscoveryPaths {
    pub emulator_instance_root: Option<Vec<PathBuf>>,
    pub fastboot_file_path: Option<PathBuf>,
    pub usb_driver_socket: Option<PathBuf>,
    pub gce_instance_root: Option<PathBuf>,
    pub uart_driver_socket_dir: Option<PathBuf>,
}

impl DiscoveryPaths {
    pub fn from_context(sources: DiscoverySources, ctx: &EnvironmentContext) -> Self {
        let mut paths = Self::default();
        if sources.contains(DiscoverySources::EMULATOR) {
            // If there is an error getting the config option, it is ignored to prevent
            // ffx-strict from failing when default configuration is not overridden.
            paths.emulator_instance_root = ctx.get(keys::EMU_INSTANCE_ROOT_DIR).ok();
        }
        if sources.contains(DiscoverySources::FASTBOOT_FILE) {
            // If there is an error getting the config option, it is ignored to prevent
            // ffx-strict from failing when default configuration is not overridden.
            paths.fastboot_file_path = ctx.get(keys::FASTBOOT_FILE_PATH).ok();
        }
        if sources.contains(DiscoverySources::USB_VSOCK) {
            paths.usb_driver_socket = ctx.get(usb_driver_api::CONFIG_USB_SOCKET_PATH).ok();
            if let Some(path) = &paths.usb_driver_socket {
                try_daemon_autostart(path, ctx);
            }
        }
        if sources.contains(DiscoverySources::GCE) {
            paths.gce_instance_root = ctx.get(keys::GCE_INSTANCE_ROOT_DIR).ok();
        }
        if sources.contains(DiscoverySources::UART) {
            paths.uart_driver_socket_dir = uart_driver_socket_dir(ctx);
        }
        paths
    }

    /// Removes transport sources that cannot actually produce discovery events (for example,
    /// `USB_VSOCK` when no driver is listening on its socket, or `UART` when unconfigured) so
    /// multi-transport short-circuiting does not wait for a response that cannot arrive.
    pub fn reachable_short_circuit_sources(
        &self,
        mut sources: DiscoverySources,
    ) -> DiscoverySources {
        if sources.contains(DiscoverySources::USB_VSOCK)
            && self
                .usb_driver_socket
                .as_ref()
                .is_none_or(|p| std::os::unix::net::UnixStream::connect(p).is_err())
        {
            sources.remove(DiscoverySources::USB_VSOCK);
        }
        if sources.contains(DiscoverySources::UART) && self.uart_driver_socket_dir.is_none() {
            sources.remove(DiscoverySources::UART);
        }
        sources
    }
}

/// Returns the directory used for UART driver sockets and metadata, if configured.
pub fn uart_driver_socket_dir(ctx: &EnvironmentContext) -> Option<PathBuf> {
    ctx.get::<PathBuf, _>(SHARED_DATA_CONFIG_KEY)
        .ok()
        .or_else(|| ctx.get_shared_data_path().ok())
        .map(|p| p.join(uart_driver_api::UART_SHARED_SUBDIR))
}

pub(crate) fn build_discovery_builder_with_paths(
    sources: DiscoverySources,
    paths: &DiscoveryPaths,
    ctx: &EnvironmentContext,
) -> DiscoveryBuilder {
    let mut builder = DiscoveryBuilder::default()
        .set_source(sources)
        .with_timeout_msecs(ctx.get(keys::DISCOVERY_TIMEOUT_MS).ok());

    if sources.contains(DiscoverySources::EMULATOR) {
        builder = builder.with_emulator_instance_root(paths.emulator_instance_root.clone());
    }
    if sources.contains(DiscoverySources::FASTBOOT_FILE) {
        builder = builder.with_fastboot_devices_file_path(paths.fastboot_file_path.clone());
    }
    if sources.contains(DiscoverySources::USB_VSOCK) {
        builder = builder.with_usb_vsock_driver_socket_path(paths.usb_driver_socket.clone());
    }
    if sources.contains(DiscoverySources::GCE) {
        builder = builder.with_gce_instance_root(paths.gce_instance_root.clone());
    }
    if sources.contains(DiscoverySources::UART) {
        builder = builder.with_uart_driver_socket_dir(paths.uart_driver_socket_dir.clone());
    }

    builder
}

pub(crate) fn build_discovery_builder(
    sources: DiscoverySources,
    ctx: &EnvironmentContext,
) -> DiscoveryBuilder {
    let paths = DiscoveryPaths::from_context(sources, ctx);
    build_discovery_builder_with_paths(sources, &paths, ctx)
}

pub fn build_discovery(sources: DiscoverySources, ctx: &EnvironmentContext) -> Discovery {
    let builder = build_discovery_builder(sources, ctx);
    builder.build(ctx)
}

pub fn build_discovery_from_config(ctx: &EnvironmentContext) -> Discovery {
    build_discovery_builder_common(ctx).with_stop_on_initial_scan(true).build(ctx)
}

pub fn build_discovery_builder_common(ctx: &EnvironmentContext) -> DiscoveryBuilder {
    let mut sources = DiscoverySources::all();
    // Fastboot targets (bootloaders) are not ssh-able and do not support target
    // address resolution, so we exclude them from configuration-based discovery.
    sources.remove(DiscoverySources::USB_FASTBOOT | DiscoverySources::FASTBOOT_FILE);
    let transport = TransportConfig::from_context(ctx);
    if !transport.usb {
        sources.remove(DiscoverySources::USB_VSOCK);
    }
    if !transport.network {
        sources.remove(DiscoverySources::MDNS | DiscoverySources::MANUAL | DiscoverySources::GCE);
    }
    if !transport.uart_discovery_enabled() {
        sources.remove(DiscoverySources::UART);
    }
    build_discovery_builder(sources, ctx)
}

fn handle_transport_sources(th: &TargetHandle, vsock_enabled: bool) -> DiscoverySources {
    match &th.state {
        discovery::TargetState::Product { addrs, .. } => {
            if addrs.is_empty() {
                return DiscoverySources::all();
            }
            let mut seen = DiscoverySources::empty();
            for addr in addrs {
                match addr {
                    TargetAddr::Net(_) => seen.insert(DiscoverySources::MDNS),
                    TargetAddr::UsbCtx(_) => seen.insert(DiscoverySources::USB_VSOCK),
                    TargetAddr::Uart(_) => seen.insert(DiscoverySources::UART),
                    TargetAddr::VSockCtx(_) => {
                        if vsock_enabled {
                            seen.insert(DiscoverySources::EMULATOR);
                        }
                    }
                }
            }
            seen
        }
        discovery::TargetState::Fastboot(_)
        | discovery::TargetState::Zedboot
        | discovery::TargetState::Unknown => DiscoverySources::all(),
    }
}

/// Short-circuits a discovery [`TargetEvent`] stream once all expected transport sources in
/// `sources` have reported a match (or immediately for non-symbolic queries).
///
/// Only treats [`TargetAddr::VSockCtx`] handles as short-circuitable emulator transports when
/// `vsock_enabled` is `true`, so a VSOCK-only handle does not short-circuit before mDNS delivers
/// an SSH address while VSOCK connectivity is disabled.
pub fn short_circuit_events_by_sources(
    stream: impl Stream<Item = TargetEvent>,
    query: TargetInfoQuery,
    sources: DiscoverySources,
    vsock_enabled: bool,
) -> impl Stream<Item = TargetEvent> {
    let expected_transports =
        sources & (DiscoverySources::MDNS | DiscoverySources::USB_VSOCK | DiscoverySources::UART);
    let wait_for_all_transports = matches!(
        query,
        TargetInfoQuery::NodenameOrId(_) | TargetInfoQuery::Nodename(_) | TargetInfoQuery::Id(_)
    );
    let is_first = matches!(query, TargetInfoQuery::First);
    let (single_target_tx, single_target_rx) = futures::channel::oneshot::channel();
    stream
        .scan((DiscoverySources::empty(), Some(single_target_tx)), move |(seen, tx), ev| {
            if tx.is_none() {
                return futures::future::ready(None);
            }
            if let TargetEvent::Added(ref th) = ev
                && !is_first
            {
                seen.insert(handle_transport_sources(th, vsock_enabled));
                if !wait_for_all_transports
                    || seen.contains(expected_transports)
                    || seen.contains(DiscoverySources::EMULATOR)
                {
                    if let Some(tx) = tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
            futures::future::ready(Some(ev))
        })
        .take_until(single_target_rx)
}

fn short_circuit_stream_by_sources(
    stream: impl Stream<Item = TargetEvent>,
    query: TargetInfoQuery,
    sources: DiscoverySources,
    vsock_enabled: bool,
) -> impl Stream<Item = TargetHandle> {
    short_circuit_events_by_sources(stream, query, sources, vsock_enabled).filter_map(|ev| {
        futures::future::ready(match ev {
            TargetEvent::Added(th) => Some(th),
            TargetEvent::Removed(_) => None,
        })
    })
}

// Return a stream of TargetHandles that come from the specified sources, and
// match the query. The discovery will return early once all enabled transport
// sources have reported a match for the query (or on the first match when only
// a single transport is active).
fn get_discovery_stream_with_sources(
    query: TargetInfoQuery,
    sources: DiscoverySources,
    ctx: &EnvironmentContext,
) -> std::result::Result<impl Stream<Item = TargetHandle>, crate::FfxTargetCrateError> {
    let paths = DiscoveryPaths::from_context(sources, ctx);
    let discovery = build_discovery_builder_with_paths(sources, &paths, ctx)
        .with_short_circuit(false)
        .with_stop_on_initial_scan(true)
        .build(ctx);
    let stream = discovery.discovery_stream(query.clone())?;
    let vsock_enabled = TransportConfig::from_context(ctx).vsock;
    let short_circuit_sources = paths.reachable_short_circuit_sources(sources);
    Ok(short_circuit_stream_by_sources(stream, query, short_circuit_sources, vsock_enabled))
}

// Return a set of TargetHandles that come from the specified sources, and match
// the query. The discovery will return early if a result "perfectly" matches the
// query (e.g. an mDNS response with the exact name requested).
async fn get_discovered_targets_with_sources(
    query: TargetInfoQuery,
    sources: DiscoverySources,
    ctx: &EnvironmentContext,
) -> Result<Vec<TargetHandle>> {
    let discovery =
        build_discovery_builder(sources, ctx).with_stop_on_initial_scan(true).build(ctx);
    discovery.discover_devices(query.clone()).await.map_err(|e| anyhow::anyhow!(e))
}

/// Attempts to resolve the query into a target's ssh-able address. It is an error
/// if the query doesn't match exactly one target.
///
/// Note: This low-level helper does **not** enforce `agent.target_ownership`. It is intended only
/// for read-only discovery/listing, target registration, and callers that explicitly manage target
/// selection outside `ffx`'s cooperative ownership checks. Callers resolving the active tool
/// target should use [`Resolution::try_from_env_context_with_resolver`] or
/// [`crate::TargetConnector`].
// Perhaps refactor as connect_to_target() -> Result<Connection>, since that seems
// to be the only way this function is used?
pub async fn resolve_target_address(
    target_spec: &TargetInfoQuery,
    use_cache: bool,
    ctx: &EnvironmentContext,
) -> Result<Resolution, FfxTargetError> {
    let source = target_source_for_query(target_spec, ctx);
    let discovery = build_discovery_from_config(ctx);
    let resolver = DefaultTargetResolver::new(discovery);
    resolver.resolve_target_address(target_spec, use_cache, ctx, source).await
}

pub struct DefaultTargetResolver {
    discovery: Discovery,
}

impl DefaultTargetResolver {
    pub fn new(discovery: Discovery) -> Self {
        Self { discovery }
    }

    pub fn discovery_timeout(&self) -> Option<Duration> {
        self.discovery.timeout()
    }

    pub fn set_discovery_timeout(&mut self, timeout: Option<Duration>) {
        self.discovery.set_timeout(timeout);
    }
}

fn discovery_sources_for_flags(
    usb: bool,
    mdns: bool,
    ctx: &EnvironmentContext,
) -> DiscoverySources {
    let mut sources = DiscoverySources::MANUAL
        | DiscoverySources::EMULATOR
        | DiscoverySources::FASTBOOT_FILE
        | DiscoverySources::GCE;
    let transport = TransportConfig::from_context(ctx);
    if usb {
        sources = sources | DiscoverySources::USB_FASTBOOT;
        if transport.usb {
            sources = sources | DiscoverySources::USB_VSOCK;
        }
    }
    if mdns && transport.network {
        sources = sources | DiscoverySources::MDNS;
    }
    if !transport.network {
        sources.remove(
            DiscoverySources::MANUAL | DiscoverySources::FASTBOOT_FILE | DiscoverySources::GCE,
        );
    }
    if transport.uart_discovery_enabled() {
        sources = sources | DiscoverySources::UART;
    }
    sources
}

/// Return a stream of handles matching the query. If a target matches the query
/// exactly (i.e. the query is the full name of the target, not a substring),
/// return the handle immediately. Otherwise, run until the timeout (default 2
/// seconds, configurable via "discovery.timeout"). The contents of the stream
/// can be filtered by USB and mDNS.
pub fn get_discovery_stream(
    query: TargetInfoQuery,
    usb: bool,
    mdns: bool,
    ctx: &EnvironmentContext,
) -> std::result::Result<impl Stream<Item = TargetHandle>, crate::FfxTargetCrateError> {
    let sources = discovery_sources_for_flags(usb, mdns, ctx);
    Ok(get_discovery_stream_with_sources(query, sources, ctx)?)
}

/// Return a list of handles matching the query. If a target matches the query
/// exactly (i.e. the query is the full name of the target, not a substring),
/// return the handle immediately. Otherwise, run until the timeout (default 2
/// seconds, configurable via "discovery.timeout"). The contents of the set can
/// be filtered by USB and mDNS.
pub async fn get_discovered_targets(
    query: TargetInfoQuery,
    usb: bool,
    mdns: bool,
    ctx: &EnvironmentContext,
) -> std::result::Result<Vec<TargetHandle>, crate::FfxTargetCrateError> {
    let sources = discovery_sources_for_flags(usb, mdns, ctx);
    // Get nodename, in case we're trying to find an exact match
    Ok(get_discovered_targets_with_sources(query, sources, ctx).await?)
}

impl TargetResolver for DefaultTargetResolver {
    async fn discovered_targets(&self, query: TargetInfoQuery) -> Result<Vec<TargetHandle>> {
        self.discovery
            .discover_devices(query.clone())
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .or_analytics(PointOfFailure::DiscoveryFailure {
                query: Some(query.to_analytics_tag()),
                discovery_sources: self.discovery.sources(),
            })
            .await
    }

    async fn try_resolve_manual_target(
        &self,
        name: &str,
        ctx: &EnvironmentContext,
    ) -> Result<Option<Resolution>> {
        // This is something that is often mocked for testing. An improvement here would be to use the
        // environment context for locating manual targets.
        let finder = manual_targets::Config::new_from_context(ctx);
        let ssh_timeout: u64 = ctx.get(CONFIG_TARGET_SSH_TIMEOUT).unwrap_or(DEFAULT_SSH_TIMEOUT_MS);
        let ssh_timeout = Duration::from_millis(ssh_timeout);
        let mut res = None;
        for t in manual_targets::watcher::parse_manual_targets(&finder).await.into_iter() {
            let addr = t.addr();
            let resolution = Resolution::from_addr(addr);
            let identify = resolution
                .identify(ctx)
                .on_timeout(ssh_timeout, || {
                    Err(crate::error::TargetResolutionError::ManualTargetTimeout {
                        addr,
                        timeout: ssh_timeout,
                    }
                    .into())
                })
                .await?;

            if identify.nodename == Some(String::from(name)) {
                let mut resolution = resolution;
                resolution.resolved_serial =
                    non_default_serial(identify.serial_number.as_deref()).map(str::to_owned);
                res = Some(resolution);
            }
        }
        Ok(res)
    }
}

enum ResolutionTarget {
    Addr(SocketAddr),
    Usb(u32),
    Vsock(u32),
    Uart(String),
    TestMock(Box<dyn Fn() -> Result<Connection> + Send + Sync>),
    TestMockAsync(Box<dyn Fn() -> BoxFuture<'static, Result<Connection>> + Send + Sync>),
}

impl Debug for ResolutionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Addr(arg0) => f.debug_tuple("Addr").field(arg0).finish(),
            Self::Usb(arg0) => f.debug_tuple("Usb").field(arg0).finish(),
            Self::Vsock(arg0) => f.debug_tuple("Vsock").field(arg0).finish(),
            Self::Uart(arg0) => f.debug_tuple("Uart").field(arg0).finish(),
            Self::TestMock(_) => f.debug_tuple("TestMock").field(&"..").finish(),
            Self::TestMockAsync(_) => f.debug_tuple("TestMockAsync").field(&"..").finish(),
        }
    }
}

// When choosing an address for resolution, we choose in the following order:
// - any VSock address
// - any USB address
// - any link-local V6 address
// - any other network address
// - any UART address
fn choose_address_from_addresses(
    nodename: &Option<String>,
    addresses: &[TargetAddr],
) -> Option<TargetAddr> {
    if addresses.is_empty() {
        log::warn!("Target discovered but does not contain addresses: {nodename:?}");
        return None;
    }
    Some(
        addresses
            .iter()
            .cloned()
            .min_by(TargetAddr::compare_by_priority)
            .expect("Address list mysteriously became empty!"),
    )
}

impl From<TargetAddr> for ResolutionTarget {
    fn from(addr: TargetAddr) -> Self {
        match addr {
            TargetAddr::Net(sock) => {
                let addr: SocketAddr = replace_default_port(sock);
                Self::Addr(addr)
            }
            TargetAddr::VSockCtx(cid) => Self::Vsock(cid),
            TargetAddr::UsbCtx(cid) => Self::Usb(cid),
            TargetAddr::Uart(endpoint) => Self::Uart(endpoint),
        }
    }
}

impl ResolutionTarget {
    fn from_addrs(name: &Option<String>, addresses: &[TargetAddr]) -> Option<ResolutionTarget> {
        // We'll ignore products where we can't choose an address, e.g. because
        // they don't seem to have one.
        let addr = choose_address_from_addresses(name, addresses)?;
        Some(addr.into())
    }
    fn from_target_handle(target: &TargetHandle) -> Option<ResolutionTarget> {
        match &target.state {
            // If the target is a product, use the "best" network address from the target.
            discovery::TargetState::Product { addrs: addresses, .. } => {
                Self::from_addrs(&target.node_name, addresses)
            }
            // Resolutions are only supported for devices in Product mode
            _ => None,
        }
    }

    fn from_target_info(info: &TargetInfo) -> Option<ResolutionTarget> {
        // Resolutions are only supported for devices in Product mode.
        let Some(handle) = info.clone().into_product_target_handle() else {
            log::debug!(
                "Skipping target {:?} in unsupported state {:?}",
                info.nodename,
                info.target_state
            );
            return None;
        };
        Self::from_target_handle(&handle)
    }

    fn to_spec(&self) -> String {
        match &self {
            ResolutionTarget::Addr(ssh_addr) => {
                format!("{ssh_addr}")
            }
            ResolutionTarget::Usb(cid) => {
                format!("usb:cid:{cid}")
            }
            ResolutionTarget::Vsock(cid) => {
                format!("vsock:cid:{cid}")
            }
            ResolutionTarget::Uart(endpoint) => {
                format!("uart:{endpoint}")
            }
            ResolutionTarget::TestMock(_) | ResolutionTarget::TestMockAsync(_) => {
                format!("mock_target")
            }
        }
    }
}

#[derive(Debug)]
enum ConnectionState {
    Uninitialized,
    Connected(Arc<Connection>),
    Failed,
}

// The identity that RCS reports when it cannot ask the system for one (see `DefaultIdentifier`
// in //src/developer/remote-control/src/host_identifier.rs).
pub(crate) const DEFAULT_NODENAME: &str = "fuchsia-default-nodename";
pub(crate) const DEFAULT_SERIAL_NUMBER: &str = "fuchsia-default-serial-number";

// Returns whether `identify` is consistent with the target that `query` asked for. A target that
// does not report what the query asks about (e.g. one booted without a serial number) cannot
// contradict the query, so it is consistent with it.
//
// When a symbolic name query (`NodenameOrId` or `Nodename`) resolved via a target that also
// carried an authoritative serial number (`expected_serial`), a matching reported serial confirms
// the target's identity even when its runtime nodename differs from the host-side advertised name
// (for example, a GCE VM whose advertised instance name differs from its MAC-derived nodename).
fn identity_matches(
    query: &TargetInfoQuery,
    expected_serial: Option<&str>,
    identify: &IdentifyHostResponse,
) -> bool {
    let nodename = identify.nodename.clone().filter(|n| !n.is_empty() && n != DEFAULT_NODENAME);
    let serial = non_default_serial(identify.serial_number.as_deref()).map(str::to_owned);
    let expected_serial = non_default_serial(expected_serial);
    match query {
        TargetInfoQuery::Id(_) if serial.is_none() => true,
        TargetInfoQuery::Nodename(_) if nodename.is_none() && expected_serial.is_none() => true,
        _ if nodename.is_none() && serial.is_none() => true,
        TargetInfoQuery::NodenameOrId(_) | TargetInfoQuery::Nodename(_)
            if expected_serial.is_some_and(|expected| serial.as_deref() == Some(expected)) =>
        {
            true
        }
        _ => query.match_description(&discovery::Description {
            nodename,
            serial,
            ..Default::default()
        }),
    }
}

// Group the information collected when resolving the address, including the
// established connection and cached `IdentifyHostResponse` so callers do not
// re-connect or re-identify the same target.
#[derive(Debug)]
pub struct Resolution {
    target: ResolutionTarget,
    discovered: Option<TargetHandle>,
    // Set when loaded from the non-strict discovery cache, and cleared once a connection to the
    // target succeeds, so it only marks resolutions that have not been verified against a live
    // target.
    from_cache: AtomicBool,
    // Symbolic query (`id:<serial>` or `<nodename>`) that produced this resolution, used to
    // verify the connected target's IdentifyHost identity. `None` for direct-address and
    // wildcard (`First`) queries.
    expected_query: Option<TargetInfoQuery>,
    // Authoritative serial number carried by the discovered/cached target when a symbolic name
    // query matched its advertised `node_name`. Used by `verify_identity` when the host-side
    // advertised name differs from the guest's runtime nodename (such as GCE instances).
    expected_serial: Option<String>,
    // Non-default serial number reported by discovery, cache, or manual-target identification,
    // used for cooperative `agent.target_ownership` checks before connecting.
    resolved_serial: Option<String>,
    connection: Mutex<ConnectionState>,
    identify_host_response: Mutex<Option<IdentifyHostResponse>>,
}

impl Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        write!(f, "Target: {:?}", self.target)?;
        if let Some(discovered) = &self.discovered {
            write!(f, " Discovered: {}", discovered)?;
        }
        Ok(())
    }
}

impl Resolution {
    fn from_target(target: ResolutionTarget) -> Self {
        Self {
            target,
            discovered: None,
            from_cache: AtomicBool::new(false),
            expected_query: None,
            expected_serial: None,
            resolved_serial: None,
            connection: Mutex::new(ConnectionState::Uninitialized),
            identify_host_response: Mutex::new(None),
        }
    }

    /// Returns `true` if this [`Resolution`] was loaded from the non-strict discovery cache and
    /// has not yet been verified by a successful connection.
    pub fn from_cache(&self) -> bool {
        self.from_cache.load(Ordering::Relaxed)
    }

    fn from_addr(sa: SocketAddr) -> Self {
        let scope_id = if let SocketAddr::V6(addr) = sa { addr.scope_id() } else { 0 };
        let port = match sa.port() {
            0 => TARGET_DEFAULT_PORT,
            p => p,
        };
        let addr = TargetIpAddr::new(sa.ip(), scope_id, port).into();
        Self::from_target(ResolutionTarget::Addr(addr))
    }

    /// Probes a single target directly at `addr` via `IdentifyHost` and returns its [`TargetInfo`]
    /// without running discovery, consulting the discovery cache, or enforcing
    /// `agent.target_ownership`.
    ///
    /// - [`TargetAddr::Net`] addresses with port `0` are rewritten to `TARGET_DEFAULT_PORT` (`22`)
    ///   via `From<TargetAddr> for ResolutionTarget`.
    /// - `expected_query` is unset, so no `IdentifyHost` identity verification is performed.
    /// - Transport enablement (`connectivity.enable_*`) and [`TargetAddr::Uart`] endpoint
    ///   validation are deferred until connection.
    /// - Non-read-only callers resolving the active target should use
    ///   [`Resolution::try_from_env_context_with_resolver`] or [`crate::TargetConnector`].
    ///
    /// # Errors
    ///
    /// Returns an error if connecting to `addr` or querying `IdentifyHost` fails.
    pub async fn probe_target_addr(
        addr: TargetAddr,
        context: &EnvironmentContext,
    ) -> Result<TargetInfo> {
        Self::from_target(addr.clone().into()).get_target_info(addr, context).await
    }

    pub fn from_target_handle(
        th: TargetHandle,
    ) -> std::result::Result<Self, crate::FfxTargetCrateError> {
        let target = ResolutionTarget::from_target_handle(&th).ok_or_else(|| {
            crate::error::TargetResolutionError::MissingProductAddress {
                node_name: th.node_name.clone(),
            }
        })?;
        let resolved_serial = handle_serial(&th).map(str::to_owned);
        Ok(Self { discovered: Some(th), resolved_serial, ..Self::from_target(target) })
    }

    pub fn addr(&self) -> std::result::Result<SocketAddr, crate::FfxTargetCrateError> {
        match self.target {
            ResolutionTarget::Addr(addr) => Ok(addr),
            _ => Err(crate::error::TargetResolutionError::NonNetworkTarget.into()),
        }
    }

    pub fn mock(f: impl Fn() -> Result<Connection> + Send + Sync + 'static) -> Self {
        Self::from_target(ResolutionTarget::TestMock(Box::new(f)))
    }

    pub fn mock_async<F, Fut>(f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Connection>> + Send + 'static,
    {
        Self::from_target(ResolutionTarget::TestMockAsync(Box::new(move || Box::pin(f()))))
    }

    pub async fn set_connection_for_test(&self, connection: Option<Connection>) {
        *self.connection.lock().await = match connection {
            Some(conn) => ConnectionState::Connected(Arc::new(conn)),
            None => ConnectionState::Uninitialized,
        };
    }

    pub fn usb_cid(&self) -> Option<u32> {
        if let ResolutionTarget::Usb(cid) = &self.target { Some(*cid) } else { None }
    }

    pub fn vsock_cid(&self) -> Option<u32> {
        if let ResolutionTarget::Vsock(cid) = &self.target { Some(*cid) } else { None }
    }

    /// Returns the target UART endpoint if this resolution represents a serial connection.
    ///
    /// # Returns
    ///
    /// Returns `Some(endpoint)` containing the UART endpoint string,
    /// or `None` if this target resolves over a network or USB/VSOCK connection.
    pub fn uart_endpoint(&self) -> Option<String> {
        if let ResolutionTarget::Uart(endpoint) = &self.target {
            Some(endpoint.clone())
        } else {
            None
        }
    }

    pub fn target_spec(&self) -> String {
        self.target.to_spec()
    }

    pub async fn is_usable(&self) -> bool {
        // Acquire the lock to read the connection state. Note that this may suspend/block if a
        // connection attempt is currently in progress (which holds the lock). This blocking is
        // correct and desirable: it prevents duplicate, parallel connection attempts by forcing
        // us to wait and see if the in-progress attempt succeeds.
        match &*self.connection.lock().await {
            // We lazily connect to the target (some callers like SshAddrHolder only query the
            // address without connecting). An Uninitialized state is still considered healthy/usable
            // because we haven't failed any connection attempts yet.
            ConnectionState::Uninitialized => {
                log::debug!(
                    "Resolution::is_usable(): connection is uninitialized for target {:?}",
                    self.target
                );
                true
            }
            ConnectionState::Connected(conn) => {
                if conn.is_terminated() {
                    log::debug!(
                        "Resolution::is_usable(): connection is terminated for target {:?}",
                        self.target
                    );
                    false
                } else {
                    log::debug!(
                        "Resolution::is_usable(): connection is active for target {:?}",
                        self.target
                    );
                    true
                }
            }
            // If connection failed, we treat the cache entry as unusable to force eviction and
            // re-resolution. Even if this results in a false positive (e.g. the target recovered
            // at the same address by the time we check), re-resolution is safe and necessary in
            // cases where the target address has changed.
            ConnectionState::Failed => {
                log::debug!(
                    "Resolution::is_usable(): previous connection attempt failed for target {:?}",
                    self.target
                );
                false
            }
        }
    }

    pub async fn get_connection(
        &self,
        context: &EnvironmentContext,
    ) -> std::result::Result<Arc<Connection>, crate::FfxTargetCrateError> {
        // Hold a lock to make sure only one connection is being initialized at a time.
        // Note that this is a tokio Mutex, not a std Mutex, so it's safe to hold across
        // await points.
        let mut conn_guard = self.connection.lock().await;

        if let ConnectionState::Connected(conn) = &*conn_guard
            && !conn.is_terminated()
        {
            return Ok(conn.clone());
        }

        // Transition to `Failed` before awaiting `connect_new` so that if this future is
        // cancelled by a caller's timeout while `connect_new` is pending, the resolution is
        // still marked as unusable (`is_usable() == false`) and will be re-resolved on the
        // next attempt.
        *conn_guard = ConnectionState::Failed;

        let conn_res =
            self.connect_new(context).await.map_err(|err| self.explain_unreachable(err, context));
        match &conn_res {
            Ok(conn) => {
                self.from_cache.store(false, Ordering::Relaxed);
                *conn_guard = ConnectionState::Connected(conn.clone());
            }
            Err(_) => {
                // If a connection attempt fails, invalidate the discovery cache file so subsequent
                // attempts re-discover rather than pinning to a stale or unreachable cached entry.
                if let Err(e) = crate::cache::remove_target_cache(context) {
                    log::debug!("Failed to remove target cache on connection failure: {e:?}");
                }
            }
        }
        conn_res
    }

    // Names the query and the address it was registered at when a strict-mode target can't be
    // reached, since the transport's error shows neither and a stale registry entry is a likely
    // cause.
    fn explain_unreachable(
        &self,
        err: crate::FfxTargetCrateError,
        context: &EnvironmentContext,
    ) -> crate::FfxTargetCrateError {
        match (err, &self.expected_query) {
            (
                crate::FfxTargetCrateError::Knock(crate::KnockError::NonCritical(source)),
                Some(query),
            ) if context.is_strict() => crate::KnockError::NonCritical(
                crate::KnockNonCriticalError::RegisteredTargetUnreachable {
                    query: query.to_string(),
                    target_spec: self.target_spec(),
                    source: Box::new(source),
                },
            )
            .into(),
            (err, _) => err,
        }
    }

    // Checks that the target reached by `conn` is the one that `query` asked for, so that an
    // address which now belongs to a different device is not mistaken for the target.
    async fn verify_identity(
        &self,
        conn: &Connection,
        query: &TargetInfoQuery,
        context: &EnvironmentContext,
    ) -> std::result::Result<(), crate::FfxTargetCrateError> {
        let target_spec = self.target_spec();
        let answer_fut = async {
            let rcs_proxy = conn.rcs_proxy().await.map_err(|e| e.to_string())?;
            let res = rcs_proxy.identify_host().await.map_err(|e| e.to_string())?;
            Ok::<_, String>((rcs_proxy, res))
        };
        // Only apply an explicit legacy `target.host_pipe_ssh_timeout` override here; `connect_new`
        // bounds the overall connection attempt with `target.connect_timeout_secs`.
        let answer = match context.get::<u64, _>(CONFIG_TARGET_SSH_TIMEOUT) {
            Ok(timeout_ms) => {
                answer_fut
                    .on_timeout(Duration::from_millis(timeout_ms), || Err("timed out".into()))
                    .await
            }
            Err(_) => answer_fut.await,
        };
        let (rcs_proxy, identify) = match answer {
            Ok((rcs_proxy, Ok(identify))) => (rcs_proxy, identify),
            Ok((rcs_proxy, Err(e))) => {
                log::warn!("Cannot verify that {target_spec} is '{query}': IdentifyHost: {e:?}");
                conn.stash_rcs_proxy(rcs_proxy).await;
                return Ok(());
            }
            // The target did not answer, so report a failed connection, which callers may retry.
            Err(why) => {
                return Err(crate::KnockError::NonCritical(
                    crate::KnockNonCriticalError::RcsKnockFailed {
                        detail: format!("IdentifyHost on {target_spec}: {why}"),
                    },
                )
                .into());
            }
        };
        if !identity_matches(query, self.expected_serial.as_deref(), &identify) {
            return Err(crate::error::TargetResolutionError::IdentityMismatch {
                expected_query: query.to_string(),
                target_spec,
                actual_nodename: identify.nodename,
                actual_serial: identify.serial_number,
            }
            .into());
        }
        conn.stash_rcs_proxy(rcs_proxy).await;
        // Save `identify()` a second IdentifyHost call. `identify()` does not hold this lock
        // while it connects, so this only fails if another `identify()` is asking right now.
        if let Ok(mut cached) = self.identify_host_response.try_lock() {
            *cached = Some(identify);
        }
        Ok(())
    }

    async fn connect_new(
        &self,
        context: &EnvironmentContext,
    ) -> std::result::Result<Arc<Connection>, crate::FfxTargetCrateError> {
        let timeout = target_connect_timeout(context);
        let target_spec = self.target_spec();
        async {
            let transport = TransportConfig::from_context(context);
            let conn = match &self.target {
                ResolutionTarget::Addr(socket_addr) => {
                    if !transport.network {
                        return Err(crate::error::TargetResolutionError::NetworkDisabled.into());
                    }
                    let connector = SshConnector::new(
                        netext::ScopedSocketAddr::from_socket_addr(*socket_addr)?,
                        context,
                    )?;
                    emit_target_connection_event("SSH").await;
                    Connection::new(connector).await.map_err(crate::KnockError::from)?
                }
                ResolutionTarget::Usb(cid) => {
                    if !transport.usb {
                        return Err(crate::error::TargetResolutionError::UsbDisabled.into());
                    }
                    let connector = UsbConnector::new(*cid, context).await?;
                    emit_target_connection_event("USB").await;
                    Connection::new(connector).await.map_err(crate::KnockError::from)?
                }
                ResolutionTarget::Vsock(cid) => {
                    if !transport.vsock {
                        return Err(crate::error::TargetResolutionError::VsockDisabled.into());
                    }
                    let connector = VSockConnector::new(*cid);
                    emit_target_connection_event("VSOCK").await;
                    Connection::new(connector).await.map_err(crate::KnockError::from)?
                }
                ResolutionTarget::Uart(endpoint) => {
                    let connector = UartConnector::new(endpoint.clone(), context)?;
                    emit_target_connection_event("UART").await;
                    Connection::new(connector).await.map_err(crate::KnockError::from)?
                }
                ResolutionTarget::TestMock(f) => f()?,
                ResolutionTarget::TestMockAsync(f) => f().await?,
            };

            if let Some(query) = &self.expected_query {
                self.verify_identity(&conn, query, context).await?;
            }
            Ok(Arc::new(conn))
        }
        .on_timeout(timeout, || {
            Err(crate::KnockError::NonCritical(crate::KnockNonCriticalError::Timeout {
                detail: format!(
                    "timed out connecting to {} after {timeout:?}",
                    safe_string::TermSafe::from_str_escaped(&target_spec),
                ),
            })
            .into())
        })
        .await
    }

    pub fn get_connection_if_already_established(&self) -> Option<Arc<Connection>> {
        if let Ok(guard) = self.connection.try_lock() {
            match &*guard {
                ConnectionState::Connected(conn) => Some(conn.clone()),
                _ => None,
            }
        } else {
            None
        }
    }

    pub async fn identify(
        &self,
        context: &EnvironmentContext,
    ) -> std::result::Result<IdentifyHostResponse, crate::FfxTargetCrateError> {
        if let Some(identify) = self.identify_host_response.lock().await.clone() {
            return Ok(identify);
        }
        // Connect before taking the lock, so that a connection that verifies the target's
        // identity can record the response it got instead of this asking again.
        let conn = self.get_connection(context).await?;
        // Hold a lock to make sure only one IdentifyHost is being called at a time.
        // Note that this is a tokio Mutex, not a std Mutex, so it's safe to hold across
        // await points.
        let mut identify_guard = self.identify_host_response.lock().await;
        if identify_guard.is_none() {
            let rcs_proxy = conn.rcs_proxy().await?;
            let res = rcs_proxy.identify_host().await?;
            conn.stash_rcs_proxy(rcs_proxy).await;
            let identify = res.map_err(crate::FfxTargetCrateError::IdentifyHost)?;
            *identify_guard = Some(identify);
        }
        // Unwrap safety: either the guard was already Some(), or we just initialized it with Some()
        Ok(identify_guard.as_ref().unwrap().clone())
    }

    pub async fn get_target_info(
        &self,
        addr: TargetAddr,
        context: &EnvironmentContext,
    ) -> Result<TargetInfo> {
        let identify = self.identify(context).await?;
        // This is only called in a situation where we started from an address, so we're
        // going to only return that address. The problem is that we can't really trust
        // the result of IdentifyHost: its "addresses" don't include the port.
        Ok(TargetInfo {
            nodename: identify.nodename,
            addresses: vec![addr],
            // If we could Identify, then clearly RCS is up
            rcs_state: info::RemoteControlState::Up,
            target_state: info::TargetState::Product,
            product_config: identify.product_config,
            board_config: identify.board_config,
            serial_number: identify.serial_number,
            // "is_manual" is not available without discovery, but manual targets are going away, so this is reasonable
            is_manual: false,
            boot_id: identify.boot_id,
            is_default: None,
        })
    }
}

async fn emit_target_connection_event(ty: &str) {
    let _ = analytics::add_custom_event(
        Some("ffx_target_connection"),
        Some(ty),
        None,
        [].into_iter().collect(),
    )
    .await;
}

async fn emit_cache_event(status: &'static str, query_type: &str) {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("status", analytics::GA4Value::from(status));
    fields.insert("query_type", analytics::GA4Value::from(query_type));
    let _ =
        analytics::add_custom_event(Some("ffx_target_resolution_cache"), None, None, fields).await;
}

impl Resolution {
    pub async fn try_from_env_context_with_resolver<R: TargetResolver>(
        resolver: &R,
        env: &EnvironmentContext,
        use_cache: bool,
    ) -> ffx_command_error::Result<Self> {
        let (target_spec, source) = get_target_specifier_with_source(env)?;
        if env.is_strict() && target_spec.is_none() {
            return Err(user_error!(
                "You must specify a target via `-t <target_name>` before any command arguments"
            )
            .into());
        }
        let spec: TargetInfoQuery = TargetInfoQuery::try_from(target_spec)
            .map_err(|e| user_error!("Invalid target specifier: {}", e))?;
        // Note: `EnvironmentContext::strict` leaves `env_vars` empty by design, so cooperative
        // agent detection is inactive under `--strict`.
        verify_query_pre_discovery(env, &spec)?;

        let use_cache = use_cache && !ffx_agent::is_target_ownership_active(env);
        let resolution = resolver
            .resolve_target_address(&spec, use_cache, env, source)
            .await
            .map_err(|e| crate::FfxTargetCrateError::from(e).into_command_error())?;
        verify_resolution_ownership(env, &resolution, &spec)?;
        Ok(resolution)
    }

    pub async fn try_from_env_context_with_cache(
        env: &EnvironmentContext,
        use_cache: bool,
    ) -> ffx_command_error::Result<Self> {
        let discovery = build_discovery_from_config(env);
        let resolver = DefaultTargetResolver::new(discovery);
        Self::try_from_env_context_with_resolver(&resolver, env, use_cache).await
    }
}

impl TryFromEnvContext for Resolution {
    fn try_from_env_context<'a>(
        env: &'a EnvironmentContext,
    ) -> LocalBoxFuture<'a, ffx_command_error::Result<Self>> {
        Box::pin(async { Self::try_from_env_context_with_cache(env, true).await })
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::ssh_connector::test::write_mock_ssh;
    use fdomain_client::fidl::Proxy as _;
    use fdomain_fuchsia_developer_remotecontrol as rcs_fidl;
    use ffx_config::environment::ExecutableKind;
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::sys::wait::{WaitPidFlag, waitpid};
    use nix::unistd::Pid;
    use std::cmp::Ordering;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
    use std::sync::atomic::Ordering as AtomicOrdering;
    use std::time::Instant;

    #[fuchsia::test]
    fn test_resolution_target_from_target_addr() {
        let v4_default_port = TargetAddr::Net(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        assert!(matches!(
            ResolutionTarget::from(v4_default_port),
            ResolutionTarget::Addr(sa) if sa == SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), TARGET_DEFAULT_PORT)
        ));

        let v6_scoped = TargetAddr::Net(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            8022,
            0,
            7,
        )));
        assert!(matches!(
            ResolutionTarget::from(v6_scoped),
            ResolutionTarget::Addr(SocketAddr::V6(sa)) if sa.port() == 8022 && sa.scope_id() == 7
        ));

        assert!(matches!(
            ResolutionTarget::from(TargetAddr::VSockCtx(42)),
            ResolutionTarget::Vsock(42)
        ));
        assert!(matches!(ResolutionTarget::from(TargetAddr::UsbCtx(9)), ResolutionTarget::Usb(9)));
        assert!(matches!(
            ResolutionTarget::from(TargetAddr::Uart("/dev/ttyUSB0".to_string())),
            ResolutionTarget::Uart(ep) if ep == "/dev/ttyUSB0"
        ));
    }

    #[fuchsia::test]
    async fn test_sort_socket_addrs() {
        struct TestCase {
            a1: SocketAddr,
            a2: SocketAddr,
            want_res: Ordering,
            name: String,
        }

        let cases: Vec<TestCase> = vec![
            TestCase {
                a1: "127.0.0.1:8082".parse().expect("Valid SocketAddr"),
                a2: "[::1]:8082".parse().expect("Valid SocketAddr"),
                want_res: Ordering::Equal,
                name: "Loopback v4 and v6 equal".to_string(),
            },
            TestCase {
                a1: "192.168.1.1:8082".parse().expect("Valid SocketAddr"),
                a2: "[2002:2::%2]:8082".parse().expect("Valid SocketAddr"),
                want_res: Ordering::Equal,
                name: "Non local v4 and non local v6 local equal".to_string(),
            },
            TestCase {
                // Local
                a1: SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::new(0xfe80, 0, 0, 0, 1, 6, 7, 8),
                    8080,
                    0,
                    1,
                )),
                // Non Local
                a2: SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::new(0x2607, 0xf8b0, 0x4005, 0x805, 0, 0, 0, 0x200e),
                    8080,
                    0,
                    1,
                )),
                want_res: Ordering::Less,
                name: "local v6 and non v6 local less".to_string(),
            },
            TestCase {
                // Local
                a1: SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::new(0xfe80, 0, 0, 0, 1, 6, 7, 8),
                    8080,
                    0,
                    1,
                )),
                // Local
                a2: SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::new(0xfe80, 0, 0, 0, 2, 6, 7, 8),
                    8080,
                    0,
                    1,
                )),
                want_res: Ordering::Equal,
                name: "local v6 and local v6 local equal".to_string(),
            },
        ];

        for case in cases {
            let got = TargetAddr::compare_socket_addrs_by_priority(&case.a1, &case.a2);
            assert_eq!(
                got, case.want_res,
                "TestCase: {0}. Results differ: {1:?}, {2:?}",
                case.name, got, case.want_res
            );
        }
    }

    fn get_addr_and_spec() -> (SocketAddr, TargetInfoQuery) {
        let addr = "127.0.0.1:123".to_string();
        let addr_spec =
            TargetInfoQuery::Addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 123));
        let sa = addr.parse::<SocketAddr>().unwrap();
        (sa, addr_spec)
    }

    fn make_target_handle_for_product(name: &str, sa: SocketAddr) -> TargetHandle {
        let state = discovery::TargetState::Product { addrs: vec![sa.into()], serial: None };
        let th = TargetHandle { node_name: Some(String::from(name)), state, manual: false };
        th
    }

    #[fuchsia::test]
    async fn test_expect_single_target_empty() {
        let query = TargetInfoQuery::NodenameOrId("foo".to_string());
        let handles: Vec<TargetHandle> = vec![];
        let res = expect_single_target(&query, handles, None);
        assert!(res.is_err());
        let err = res.unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
        ));
    }

    #[fuchsia::test]
    async fn test_expect_single_target_single() {
        let query = TargetInfoQuery::NodenameOrId("foo".to_string());
        let handle = make_target_handle_for_product("foo", "127.0.0.1:8080".parse().unwrap());
        let handles = vec![handle.clone()];
        let res = expect_single_target(&query, handles, None);
        assert!(res.is_ok());
        assert_eq!(res.unwrap(), handle);
    }

    #[fuchsia::test]
    async fn test_expect_single_target_multiple() {
        let query = TargetInfoQuery::NodenameOrId("foo".to_string());
        let handle1 = make_target_handle_for_product("foo", "127.0.0.1:8080".parse().unwrap());
        let handle2 = make_target_handle_for_product("bar", "127.0.0.1:8081".parse().unwrap());
        let handles = vec![handle1, handle2];
        let res = expect_single_target(&query, handles, None);
        assert!(res.is_err());
        let err = res.unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::QueryAmbiguous, .. }
        ));
    }

    #[fuchsia::test]
    async fn test_get_target_info_serial() {
        let test_env = ffx_config::test_init().unwrap();
        let sa: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let addr = TargetAddr::Net(sa.clone());
        let resolution = Resolution::from_addr(sa);
        let mut identify = IdentifyHostResponse::default();
        identify.nodename = Some("test-node".to_string());
        identify.serial_number = Some("test_serial_123".to_string());
        *resolution.identify_host_response.lock().await = Some(identify);

        let info = resolution.get_target_info(addr, &test_env.context).await.unwrap();

        assert_eq!(info.serial_number, Some("test_serial_123".to_string()));
    }

    #[fuchsia::test]
    async fn test_resolution_tracks_failed_connection() {
        let test_env = ffx_config::test_init().unwrap();
        let resolution = Resolution::from_target(ResolutionTarget::TestMock(Box::new(|| {
            Err(anyhow::anyhow!("Mock connection failure"))
        })));

        // Initially it is usable
        assert!(resolution.is_usable().await);

        // Attempt to connect, which fails
        let res = resolution.get_connection(&test_env.context).await;
        assert!(res.is_err());

        // Now it should not be usable
        assert!(!resolution.is_usable().await);
    }

    #[fuchsia::test]
    async fn test_successful_connection_clears_from_cache() {
        #[derive(Debug)]
        struct PlaceholderConnector;
        impl crate::TransportConnector for PlaceholderConnector {
            const CONNECTION_TYPE: &'static str = "placeholder";
            async fn connect(
                &mut self,
            ) -> Result<crate::TargetConnection, crate::TargetConnectionError> {
                Ok(crate::TargetConnection::FDomain(crate::FDomainConnection::invalid()))
            }
        }

        let test_env = ffx_config::test_env().build().unwrap();
        let conn =
            std::sync::Mutex::new(Some(Connection::new(PlaceholderConnector).await.unwrap()));
        let resolution = Resolution::mock(move || Ok(conn.lock().unwrap().take().unwrap()));
        resolution.from_cache.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(resolution.from_cache());

        resolution.get_connection(&test_env.context).await.unwrap();
        assert!(!resolution.from_cache());
    }

    #[fuchsia::test]
    async fn test_cache_miss_falls_back_to_discovery() {
        use crate::cache::{Cache, get_discovery_cache_file};

        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir_path = temp_dir.path().to_path_buf();

        let test_env = ffx_config::test_env()
            .user_config(
                ffx_config::keys::DISCOVERY_CACHE_DIR_CONFIG,
                serde_json::json!(cache_dir_path.to_str().unwrap().to_string()),
            )
            .build()
            .unwrap();

        // Write an empty cache file (contains no targets)
        let cache_file = get_discovery_cache_file(&test_env.context).unwrap();
        let cache = Cache::new(vec![]);
        cache.save(&cache_file).unwrap();

        let mut resolver = MockTargetResolver::new();
        let name = "foobar".to_string();
        let name_spec = TargetInfoQuery::NodenameOrId(name.clone());
        let (sa, _) = get_addr_and_spec();
        let th = make_target_handle_for_product(&name, sa);

        // Even though cache exists (empty), because of cache miss, it must fall back to manual and discovery queries:
        resolver.expect_try_resolve_manual_target().return_once(move |_, _| Ok(None));
        resolver.expect_discovered_targets().return_once(move |_| Ok(vec![th]));

        let resolution = resolver
            .resolve_single_target(&name_spec, true, &test_env.context, Some(TargetSource::Default))
            .await
            .unwrap();
        assert_eq!(resolution.addr().unwrap(), sa);
    }

    #[fuchsia::test]
    async fn test_cache_hit_bypasses_discovery() {
        use crate::cache::{Cache, get_discovery_cache_file};

        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir_path = temp_dir.path().to_path_buf();

        let test_env = ffx_config::test_env()
            .user_config(
                ffx_config::keys::DISCOVERY_CACHE_DIR_CONFIG,
                serde_json::json!(cache_dir_path.to_str().unwrap().to_string()),
            )
            .build()
            .unwrap();

        // Write a cache file containing our target info!
        let cache_file = get_discovery_cache_file(&test_env.context).unwrap();
        let (sa, _) = get_addr_and_spec();

        let mut target_info = crate::TargetInfo::default();
        target_info.nodename = Some("foobar".to_string());
        target_info.target_state = info::TargetState::Product;
        target_info.addresses = vec![sa.into()];
        let cache = Cache::new(vec![target_info]);
        cache.save(&cache_file).unwrap();

        let resolver = MockTargetResolver::new();
        let name_spec = TargetInfoQuery::NodenameOrId("foobar".to_string());

        // Note: we do NOT mock expect_try_resolve_manual_target or expect_discovered_targets.
        // If the resolver attempts to call them, MockTargetResolver will panic,
        // validating that discovery was indeed bypassed on cache hit.

        let resolution = resolver
            .resolve_single_target(&name_spec, true, &test_env.context, Some(TargetSource::Default))
            .await
            .unwrap();
        assert_eq!(resolution.addr().unwrap(), sa);
    }

    // Tests that `build_discovery_from_config` reads and applies the discovery timeout from the
    // configuration key (`discovery.timeout`), in addition to filtering out fastboot sources.
    #[fuchsia::test]
    async fn test_build_discovery_from_config_reads_timeout_from_config() {
        let test_env = ffx_config::test_env()
            .user_config(ffx_config::keys::DISCOVERY_TIMEOUT_MS, 2500)
            .build()
            .unwrap();
        let discovery = build_discovery_from_config(&test_env.context);
        let sources = discovery.sources();
        assert!(!sources.contains(DiscoverySources::USB_FASTBOOT));
        assert!(!sources.contains(DiscoverySources::FASTBOOT_FILE));
        assert_eq!(discovery.timeout(), Some(Duration::from_millis(2500)));

        let no_net_env = ffx_config::test_env()
            .runtime_config(keys::NETWORK_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let no_net_sources = build_discovery_from_config(&no_net_env.context).sources();
        assert!(!no_net_sources.contains(DiscoverySources::MDNS));
        assert!(!no_net_sources.contains(DiscoverySources::MANUAL));
        assert!(!no_net_sources.contains(DiscoverySources::GCE));
        assert!(no_net_sources.contains(DiscoverySources::USB_VSOCK));
    }

    // Tests that `build_discovery_from_config_with_timeout` overrides any timeout configured
    // in the environment context with the explicitly requested timeout (e.g. `None` for indefinite discovery),
    // and that `DefaultTargetResolver::set_discovery_timeout` can dynamically update the timeout afterwards.
    #[fuchsia::test]
    async fn test_build_discovery_from_config_maybe_indef() {
        let test_env = ffx_config::test_env()
            .user_config(ffx_config::keys::DISCOVERY_TIMEOUT_MS, 2500)
            .build()
            .unwrap();
        let discovery = build_discovery_builder_common(&test_env.context)
            .with_timeout_msecs(None)
            .build(&test_env.context);
        let sources = discovery.sources();
        assert!(!sources.contains(DiscoverySources::USB_FASTBOOT));
        assert!(!sources.contains(DiscoverySources::FASTBOOT_FILE));
        // Overrides configured 2500ms with None (indefinite)
        assert_eq!(discovery.timeout(), None);

        let mut resolver = DefaultTargetResolver::new(discovery);
        assert_eq!(resolver.discovery_timeout(), None);

        resolver.set_discovery_timeout(Some(Duration::from_millis(100)));
        assert_eq!(resolver.discovery_timeout(), Some(Duration::from_millis(100)));
    }

    #[fuchsia::test]
    async fn test_connection_failure_removes_discovery_cache() {
        use crate::cache::{Cache, get_discovery_cache_file};

        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir_path = temp_dir.path().to_path_buf();

        let test_env = ffx_config::test_env()
            .user_config(
                ffx_config::keys::DISCOVERY_CACHE_DIR_CONFIG,
                serde_json::json!(cache_dir_path.to_str().unwrap()),
            )
            .build()
            .unwrap();

        // Write a cache file containing target info
        let cache_file = get_discovery_cache_file(&test_env.context).unwrap();
        let sa: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let mut target_info = crate::TargetInfo::default();
        target_info.nodename = Some("test-target".to_string());
        target_info.target_state = info::TargetState::Product;
        target_info.addresses = vec![sa.into()];
        let cache = Cache::new(vec![target_info]);
        cache.save(&cache_file).unwrap();

        assert!(cache_file.exists());

        // Create a Resolution that fails to connect
        let resolution = Resolution::from_target(ResolutionTarget::TestMock(Box::new(|| {
            Err(anyhow::anyhow!("Connection error"))
        })));

        let res = resolution.get_connection(&test_env.context).await;
        assert!(res.is_err());

        // Cache file should now have been removed
        assert!(!cache_file.exists());
    }

    #[fuchsia::test]
    async fn test_resolve_target_address_explicit_usb() {
        let test_env = ffx_config::test_init().unwrap();
        let resolver = MockTargetResolver::new();
        let usb_spec = TargetInfoQuery::Usb(42);
        // Note: MockTargetResolver has no expectations configured.
        // If resolution falls back to discovery, this test will panic,
        // verifying that explicit USB resolution returns immediately.
        let res = resolver
            .resolve_target_address(&usb_spec, false, &test_env.context, None)
            .await
            .unwrap();
        assert_eq!(res.usb_cid(), Some(42));
        assert_eq!(res.vsock_cid(), None);
        assert_eq!(res.target_spec(), "usb:cid:42");
        assert!(matches!(
            res.addr().unwrap_err(),
            crate::FfxTargetCrateError::Resolution(
                crate::error::TargetResolutionError::NonNetworkTarget
            )
        ));
    }

    #[fuchsia::test]
    async fn test_resolve_target_address_explicit_vsock() {
        let test_env = ffx_config::test_init().unwrap();
        let resolver = MockTargetResolver::new();
        let vsock_spec = TargetInfoQuery::VSock(12345);
        // Note: MockTargetResolver has no expectations configured.
        // If resolution falls back to discovery, this test will panic,
        // verifying that explicit VSOCK resolution returns immediately.
        let res = resolver
            .resolve_target_address(&vsock_spec, false, &test_env.context, None)
            .await
            .unwrap();
        assert_eq!(res.vsock_cid(), Some(12345));
        assert_eq!(res.usb_cid(), None);
        assert_eq!(res.target_spec(), "vsock:cid:12345");
        assert!(matches!(
            res.addr().unwrap_err(),
            crate::FfxTargetCrateError::Resolution(
                crate::error::TargetResolutionError::NonNetworkTarget
            )
        ));
    }

    #[fuchsia::test]
    async fn test_resolve_target_address_explicit_addr() {
        let test_env = ffx_config::test_init().unwrap();
        let resolver = MockTargetResolver::new();
        let (sa, addr_spec) = get_addr_and_spec();
        // Note: MockTargetResolver has no expectations configured.
        let res = resolver
            .resolve_target_address(&addr_spec, false, &test_env.context, None)
            .await
            .unwrap();
        assert_eq!(res.addr().unwrap(), sa);
        assert_eq!(res.usb_cid(), None);
        assert_eq!(res.vsock_cid(), None);
        assert_eq!(res.target_spec(), format!("{sa}"));
    }

    #[fuchsia::test]
    async fn test_resolution_try_from_env_context_usb_and_vsock() {
        let env = ffx_config::test_init().unwrap();
        let resolver = MockTargetResolver::new();

        let mut usb_ctx = env.context.clone();
        usb_ctx.override_target_specifier(&Some("usb:cid:42".to_string()));
        let res_usb = Resolution::try_from_env_context_with_resolver(&resolver, &usb_ctx, false)
            .await
            .unwrap();
        assert_eq!(res_usb.usb_cid(), Some(42));
        assert_eq!(res_usb.vsock_cid(), None);

        let mut vsock_ctx = env.context.clone();
        vsock_ctx.override_target_specifier(&Some("vsock:cid:12345".to_string()));
        let res_vsock =
            Resolution::try_from_env_context_with_resolver(&resolver, &vsock_ctx, false)
                .await
                .unwrap();
        assert_eq!(res_vsock.vsock_cid(), Some(12345));
        assert_eq!(res_vsock.usb_cid(), None);
    }

    #[fuchsia::test]
    async fn test_resolve_invalid_uart() {
        let test_env = ffx_config::test_env().build().unwrap();
        // 1. Relative path (not allowed)
        let err =
            UartConnector::new("./my-relative-port".to_string(), &test_env.context).unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
        ));

        // 2. Non-existent absolute path
        let err =
            UartConnector::new("/non/existent/port".to_string(), &test_env.context).unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
        ));

        // 3. Regular file (invalid type)
        let temp_file = tempfile::NamedTempFile::new().unwrap();
        let err =
            UartConnector::new(temp_file.path().to_string_lossy().to_string(), &test_env.context)
                .unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
        ));
    }

    pub(crate) fn assert_open_target_error(
        err: ffx_command_error::Error,
        expected: OpenTargetError,
    ) {
        assert_eq!(err.exit_code(), expected as i32, "unexpected exit code for {err:?}");
        let ffx_command_error::Error::User(e) = err else {
            panic!("Expected Error::User, got {err:?}");
        };
        let Some(errors::FfxError::OpenTargetError { err, .. }) =
            e.downcast_ref::<errors::FfxError>()
        else {
            panic!("Expected FfxError::OpenTargetError, got {e:?}");
        };
        let Some(target_errors::FfxTargetError::OpenTargetError { err: actual, .. }) =
            err.downcast_ref::<target_errors::FfxTargetError>()
        else {
            panic!("Expected FfxTargetError::OpenTargetError, got {err:?}");
        };
        assert_eq!(*actual, expected);
    }

    #[fuchsia::test]
    fn test_target_error_to_analytics_preserves_discovery_sources() {
        for sources in [DiscoverySources::empty(), DiscoverySources::all()] {
            let not_found = FfxTargetError::OpenTargetError {
                err: OpenTargetError::TargetNotFound,
                target: Some("name:my-node".to_string()),
                targets: vec![],
                target_source: None,
            };
            assert!(matches!(
                target_error_to_analytics(&not_found, sources),
                Some(PointOfFailure::NoMatchingTargets { discovery_sources, .. })
                    if discovery_sources == sources
            ));

            let ambiguous = FfxTargetError::OpenTargetError {
                err: OpenTargetError::QueryAmbiguous,
                target: Some("name:my-node".to_string()),
                targets: vec!["a".to_string(), "b".to_string()],
                target_source: None,
            };
            assert!(matches!(
                target_error_to_analytics(&ambiguous, sources),
                Some(PointOfFailure::TooManyMatchingTargets { discovery_sources, .. })
                    if discovery_sources == sources
            ));
        }

        let no_registry = FfxTargetError::OpenTargetError {
            err: OpenTargetError::NoTargetRegistry,
            target: Some("name:my-node".to_string()),
            targets: vec![],
            target_source: None,
        };
        assert!(target_error_to_analytics(&no_registry, DiscoverySources::empty()).is_none());
    }

    #[fuchsia::test]
    async fn test_try_from_env_context_target_not_found() {
        let mut env = ffx_config::test_init().unwrap();
        let mut resolver = MockTargetResolver::new();
        resolver.expect_try_resolve_manual_target().return_once(|_, _| Ok(None));
        resolver.expect_discovered_targets().return_once(|_| Ok(vec![]));

        env.context.override_target_specifier(&Some("foo".to_string()));

        let err = Resolution::try_from_env_context_with_resolver(&resolver, &env.context, false)
            .await
            .unwrap_err();
        assert_open_target_error(err, OpenTargetError::TargetNotFound);
    }

    #[fuchsia::test]
    async fn test_try_from_env_context_query_ambiguous() {
        let mut env = ffx_config::test_init().unwrap();
        let mut resolver = MockTargetResolver::new();
        resolver.expect_try_resolve_manual_target().return_once(|_, _| Ok(None));
        resolver.expect_discovered_targets().return_once(|_| {
            Ok(vec![
                make_target_handle_for_product("foo", "127.0.0.1:8080".parse().unwrap()),
                make_target_handle_for_product("foo", "127.0.0.1:8081".parse().unwrap()),
            ])
        });

        env.context.override_target_specifier(&Some("foo".to_string()));

        let err = Resolution::try_from_env_context_with_resolver(&resolver, &env.context, false)
            .await
            .unwrap_err();
        assert_open_target_error(err, OpenTargetError::QueryAmbiguous);
    }

    #[fuchsia::test]
    async fn test_try_from_env_context_explicit_address() {
        let mut env = ffx_config::test_init().unwrap();
        // Skip discovery, because explicit address is used, MockTargetResolver expectations will
        // panic if methods are called.
        let resolver = MockTargetResolver::new();

        env.context.override_target_specifier(&Some("127.0.0.1:8082".to_string()));

        let res = Resolution::try_from_env_context_with_resolver(&resolver, &env.context, false)
            .await
            .unwrap();

        assert_eq!(res.addr().unwrap(), "127.0.0.1:8082".parse::<SocketAddr>().unwrap());
    }

    #[fuchsia::test]
    async fn test_strict_resolves_id_and_nodename_from_targets_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_map =
            [("shared_data".to_owned(), serde_json::json!(temp_dir.path().to_str().unwrap()))]
                .into_iter()
                .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        let sa: SocketAddr = "192.168.1.50:8022".parse().unwrap();
        let mut target_info = crate::TargetInfo::default();
        target_info.nodename = Some("fuchsia-node".to_string());
        target_info.serial_number = Some("04012C12D45E".to_string());
        target_info.target_state = info::TargetState::Product;
        target_info.addresses = vec![sa.into()];
        crate::registry::register_targets(&strict_ctx, &[target_info]).unwrap();

        let resolver = MockTargetResolver::new();

        // 1. Resolve by `id:<serial-number>` with `use_cache = false` (simulating reconnect in strict mode).
        let id_query = TargetInfoQuery::try_from("id:04012C12D45E").unwrap();
        let res_id =
            resolver.resolve_single_target(&id_query, false, &strict_ctx, None).await.unwrap();
        assert_eq!(res_id.addr().unwrap(), sa);

        // 2. Resolve by bare nodename in strict mode.
        let name_query = TargetInfoQuery::try_from("fuchsia-node").unwrap();
        let res_name =
            resolver.resolve_single_target(&name_query, false, &strict_ctx, None).await.unwrap();
        assert_eq!(res_name.addr().unwrap(), sa);

        // 3. Resolve by explicit `name:<nodename>` in strict mode (matches nodename only, not id).
        let explicit_name_query = TargetInfoQuery::try_from("name:fuchsia-node").unwrap();
        let res_explicit_name = resolver
            .resolve_single_target(&explicit_name_query, false, &strict_ctx, None)
            .await
            .unwrap();
        assert_eq!(res_explicit_name.addr().unwrap(), sa);
        assert_eq!(res_explicit_name.expected_query, Some(explicit_name_query));
        assert_eq!(res_explicit_name.expected_serial.as_deref(), Some("04012C12D45E"));

        let id_as_name_query = TargetInfoQuery::try_from("name:04012C12D45E").unwrap();
        let err = resolver
            .resolve_single_target(&id_as_name_query, false, &strict_ctx, None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
        ));
    }

    #[fuchsia::test]
    async fn test_strict_nodename_without_registry_never_discovers() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");
        let shared_dir = temp_dir.path().join("shared");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&shared_dir).unwrap();

        let missing_file_config = [
            ("shared_data".to_owned(), serde_json::json!(shared_dir.to_str().unwrap())),
            (
                "target".to_owned(),
                serde_json::json!({"discovery_cache_dir": cache_dir.to_str().unwrap()}),
            ),
        ]
        .into_iter()
        .collect();
        let missing_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, missing_file_config).unwrap();

        let cache_file = crate::cache::get_discovery_cache_file(&missing_ctx).unwrap();
        let (sa, _) = get_addr_and_spec();
        let mut cached_info = crate::TargetInfo::default();
        cached_info.nodename = Some("cached-only-node".to_string());
        cached_info.target_state = info::TargetState::Product;
        cached_info.addresses = vec![sa.into()];
        crate::cache::Cache::new(vec![cached_info]).save(&cache_file).unwrap();

        let unconfigured_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();

        // MockTargetResolver has no expectations: calling `discovered_targets()` or
        // `try_resolve_manual_target()` panics.
        for ctx in [&missing_ctx, &unconfigured_ctx] {
            let resolver = MockTargetResolver::new();
            let query = TargetInfoQuery::try_from("name:cached-only-node").unwrap();
            let err = resolver.resolve_single_target(&query, true, ctx, None).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    FfxTargetError::OpenTargetError { err: OpenTargetError::NoTargetRegistry, .. }
                ),
                "query {query:?} returned unexpected error: {err:?}"
            );
            let cmd_err = crate::FfxTargetCrateError::from(err).into_command_error();
            assert_open_target_error(cmd_err, OpenTargetError::NoTargetRegistry);

            // Bare `NodenameOrId` is rejected on the CLI in strict mode, but internal callers such
            // as `ffx emu start` still pass it before any registry exists and retain the existing
            // discovery fallback without consulting the interactive cache.
            let discovered_sa = SocketAddr::new(sa.ip(), sa.port().wrapping_add(1).max(1));
            let mut fallback_resolver = MockTargetResolver::new();
            fallback_resolver.expect_try_resolve_manual_target().returning(|_, _| Ok(None));
            fallback_resolver.expect_discovered_targets().times(1).return_once(move |_| {
                Ok(vec![make_target_handle_for_product("cached-only-node", discovered_sa)])
            });
            let bare_query = TargetInfoQuery::try_from("cached-only-node").unwrap();
            let resolved = fallback_resolver
                .resolve_single_target(&bare_query, true, ctx, None)
                .await
                .unwrap();
            assert_eq!(resolved.addr().unwrap(), discovered_sa);
        }
    }

    #[fuchsia::test]
    async fn test_discover_single_default_target_strict_registry_only() {
        let make_strict_ctx = |shared_data: Option<&std::path::Path>, target: &str| {
            let mut map = ffx_config::ConfigMap::new();
            if let Some(dir) = shared_data {
                map.insert("shared_data".to_owned(), serde_json::json!(dir));
            }
            map.insert("target".to_owned(), serde_json::json!({ "default": target }));
            EnvironmentContext::strict(ExecutableKind::Test, map).unwrap()
        };
        let panic_discover =
            |q: TargetInfoQuery| async move { panic!("must not run active discovery for {q:?}") };

        // Missing or unconfigured registry fails with `NoTargetRegistry` without calling discovery
        // for explicit `name:<nodename>` queries.
        let dir = tempfile::tempdir().unwrap();
        for shared in [None, Some(dir.path())] {
            let ctx = make_strict_ctx(shared, "name:fuchsia-node");
            let err = discover_single_default_target_with(&ctx, panic_discover)
                .await
                .expect_err("expected NoTargetRegistry");
            assert_open_target_error(err.into_command_error(), OpenTargetError::NoTargetRegistry);
        }

        // With `targets.json` present, matching `name:` resolves without discovery, and a miss
        // returns `TargetNotFound` without discovery.
        let sa: SocketAddr = "192.168.1.50:8022".parse().unwrap();
        let mut info = TargetInfo::default();
        info.nodename = Some("fuchsia-node".to_string());
        info.serial_number = Some("SER123".to_string());
        info.target_state = info::TargetState::Product;
        info.addresses = vec![sa.into()];
        let reg_ctx = make_strict_ctx(Some(dir.path()), "name:fuchsia-node");
        crate::registry::register_targets(&reg_ctx, &[info]).unwrap();

        let handle = discover_single_default_target_with(&reg_ctx, panic_discover).await.unwrap();
        assert_eq!(handle.node_name.as_deref(), Some("fuchsia-node"));

        let miss_ctx = make_strict_ctx(Some(dir.path()), "name:other-node");
        let err = discover_single_default_target_with(&miss_ctx, panic_discover)
            .await
            .expect_err("expected TargetNotFound");
        assert_open_target_error(err.into_command_error(), OpenTargetError::TargetNotFound);

        // Transitional `id:` queries, internal bare `NodenameOrId` callers, and explicit transport
        // addresses still reach `discover`.
        for target in ["id:SER123", "fuchsia-node", "127.0.0.1:5554"] {
            let ctx = make_strict_ctx(None, target);
            let called = Arc::new(AtomicBool::new(false));
            let called_clone = Arc::clone(&called);
            let handle = discover_single_default_target_with(&ctx, move |_| async move {
                called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![make_target_handle_for_product("discovered-node", sa)])
            })
            .await
            .unwrap();
            assert!(
                called.load(std::sync::atomic::Ordering::SeqCst),
                "expected discover call for {target}"
            );
            assert_eq!(handle.node_name.as_deref(), Some("discovered-node"));
        }
    }

    #[fuchsia::test]
    async fn test_strict_miss_fails_without_discovery_or_cache() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let shared_dir = temp_dir.path().join("shared");
        std::fs::create_dir_all(&shared_dir).unwrap();

        let config_map = [
            ("shared_data".to_owned(), serde_json::json!(shared_dir.to_str().unwrap())),
            (
                "target".to_owned(),
                serde_json::json!({"discovery_cache_dir": cache_dir.to_str().unwrap()}),
            ),
        ]
        .into_iter()
        .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        // Populate the interactive discovery cache, and write an empty $SHARED_DATA/targets.json.
        let cache_file = crate::cache::get_discovery_cache_file(&strict_ctx).unwrap();
        let (sa, _) = get_addr_and_spec();
        let mut target_info = crate::TargetInfo::default();
        target_info.nodename = Some("cached-only-node".to_string());
        target_info.target_state = info::TargetState::Product;
        target_info.addresses = vec![sa.into()];
        crate::cache::Cache::new(vec![target_info]).save(&cache_file).unwrap();
        crate::registry::register_targets(&strict_ctx, &[]).unwrap();

        // MockTargetResolver has no expectations: if strict mode attempts active discovery, it will panic.
        let resolver = MockTargetResolver::new();
        let query = TargetInfoQuery::try_from("cached-only-node").unwrap();
        let err =
            resolver.resolve_single_target(&query, true, &strict_ctx, None).await.unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::TargetNotFound, .. }
        ));
    }

    #[fuchsia::test]
    async fn test_strict_missing_targets_file_falls_back_to_discovery_bypassing_cache() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let shared_dir = temp_dir.path().join("shared");
        std::fs::create_dir_all(&shared_dir).unwrap();

        let config_map = [
            ("shared_data".to_owned(), serde_json::json!(shared_dir.to_str().unwrap())),
            (
                "target".to_owned(),
                serde_json::json!({"discovery_cache_dir": cache_dir.to_str().unwrap()}),
            ),
        ]
        .into_iter()
        .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        // Populate the interactive discovery cache with a stale address, while leaving
        // $SHARED_DATA/targets.json missing.
        let cache_file = crate::cache::get_discovery_cache_file(&strict_ctx).unwrap();
        let stale_sa: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut cached_info = crate::TargetInfo::default();
        cached_info.nodename = Some("usb-node".to_string());
        cached_info.serial_number = Some("c86314704820".to_string());
        cached_info.target_state = info::TargetState::Product;
        cached_info.addresses = vec![stale_sa.into()];
        crate::cache::Cache::new(vec![cached_info]).save(&cache_file).unwrap();

        let discovered_sa: SocketAddr = "127.0.0.1:8022".parse().unwrap();
        let th = make_target_handle_for_product("usb-node", discovered_sa);
        let mut resolver = MockTargetResolver::new();
        resolver.expect_discovered_targets().return_once(move |_| Ok(vec![th]));

        let query = TargetInfoQuery::try_from("id:c86314704820").unwrap();
        let res = resolver.resolve_single_target(&query, true, &strict_ctx, None).await.unwrap();
        assert_eq!(res.addr().unwrap(), discovered_sa);
    }

    #[fuchsia::test]
    async fn test_registered_targets_duplicate_id_returns_ambiguous() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_map =
            [("shared_data".to_owned(), serde_json::json!(temp_dir.path().to_str().unwrap()))]
                .into_iter()
                .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        let mut t1 = crate::TargetInfo::default();
        t1.nodename = Some("node-1".to_string());
        t1.serial_number = Some("DUP_ID".to_string());
        t1.target_state = info::TargetState::Product;
        t1.addresses = vec!["192.168.1.10:22".parse::<SocketAddr>().unwrap().into()];

        let mut t2 = crate::TargetInfo::default();
        t2.nodename = Some("node-2".to_string());
        t2.serial_number = Some("DUP_ID".to_string());
        t2.target_state = info::TargetState::Product;
        t2.addresses = vec!["192.168.1.11:22".parse::<SocketAddr>().unwrap().into()];

        crate::registry::register_targets(&strict_ctx, &[t1, t2]).unwrap();

        let resolver = MockTargetResolver::new();
        let query = TargetInfoQuery::try_from("id:DUP_ID").unwrap();
        let err =
            resolver.resolve_single_target(&query, true, &strict_ctx, None).await.unwrap_err();
        assert!(matches!(
            err,
            FfxTargetError::OpenTargetError { err: OpenTargetError::QueryAmbiguous, .. }
        ));
    }

    #[fuchsia::test]
    async fn test_get_connection_timeout_cancellation_marks_resolution_unusable() {
        let test_env = ffx_config::test_env().build().unwrap();
        let resolution =
            Resolution::mock_async(|| futures::future::pending::<Result<Connection>>());
        assert!(resolution.is_usable().await);

        let res = resolution
            .get_connection(&test_env.context)
            .on_timeout(Duration::from_millis(10), || Err(anyhow::anyhow!("timed out").into()))
            .await;
        assert!(res.is_err());
        assert!(
            !resolution.is_usable().await,
            "Resolution should be marked unusable if get_connection is cancelled by a timeout"
        );
    }

    #[fuchsia::test]
    async fn test_target_connect_timeout_defaults_and_overrides() {
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        assert_eq!(
            target_connect_timeout(&strict_ctx),
            Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)
        );

        let default_env = ffx_config::test_env().build().unwrap();
        assert_eq!(
            target_connect_timeout(&default_env.context),
            Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)
        );

        for (raw, expected) in [
            (serde_json::json!(5), Duration::from_secs(5)),
            (serde_json::json!(0.05), Duration::from_millis(50)),
            (serde_json::json!(i32::MAX), Duration::from_secs(i32::MAX as u64)),
            (
                serde_json::json!(i64::from(i32::MAX) + 1),
                Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            ),
            (serde_json::json!(1e19), Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)),
            (serde_json::json!(0), Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)),
            (serde_json::json!(-1), Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)),
        ] {
            let env = ffx_config::test_env()
                .runtime_config(keys::TARGET_CONNECT_TIMEOUT_SECS, raw.clone())
                .build()
                .unwrap();
            assert_eq!(target_connect_timeout(&env.context), expected, "raw={raw:?}");
        }
    }

    #[fuchsia::test]
    async fn test_get_connection_times_out_within_connect_timeout_and_marks_unusable() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, AtomicOrdering::SeqCst);
            }
        }

        let env = ffx_config::test_env()
            .runtime_config(keys::TARGET_CONNECT_TIMEOUT_SECS, 0.05)
            .build()
            .unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_clone = Arc::clone(&dropped);
        let resolution = Resolution::mock_async(move || {
            let flag = DropFlag(Arc::clone(&dropped_clone));
            async move {
                let _flag = flag;
                futures::future::pending::<Result<Connection>>().await
            }
        });

        let start = Instant::now();
        let err = resolution.get_connection(&env.context).await.unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5), "elapsed={:?}", start.elapsed());
        assert!(
            matches!(
                &err,
                crate::FfxTargetCrateError::Knock(crate::KnockError::NonCritical(
                    crate::KnockNonCriticalError::Timeout { detail }
                )) if detail.contains("timed out") && detail.contains("mock_target")
            ),
            "{err:?}"
        );
        assert!(dropped.load(AtomicOrdering::SeqCst), "in-flight connect future was not dropped");
        assert!(!resolution.is_usable().await, "Resolution must be unusable after connect timeout");
        assert!(err.into_command_error().downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_get_connection_timeout_covers_identify_host_and_wraps_strict_mode() {
        let runtime_args = serde_json::json!({
            "target": { "connect_timeout_secs": 0.05 }
        })
        .as_object()
        .unwrap()
        .clone();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, runtime_args).unwrap();
        let (resolution, res, _) =
            connect_to_fake_rcs(&strict_ctx, Some("id:SER123"), FakeIdentify::Stall).await;
        let err = res.unwrap_err();
        assert!(
            matches!(
                &err,
                crate::FfxTargetCrateError::Knock(crate::KnockError::NonCritical(
                    crate::KnockNonCriticalError::RegisteredTargetUnreachable {
                        query,
                        target_spec,
                        source,
                    }
                )) if query == "id:SER123"
                    && target_spec == "mock_target"
                    && matches!(
                        source.as_ref(),
                        crate::KnockNonCriticalError::Timeout { detail }
                            if detail.contains("timed out")
                    )
            ),
            "{err:?}"
        );
        assert!(!resolution.is_usable().await);
        let cmd_err = err.into_command_error();
        assert!(
            cmd_err.to_string().contains("Cannot reach 'id:SER123' at mock_target"),
            "{cmd_err}"
        );
        assert!(cmd_err.downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_get_connection_timeout_does_not_bound_post_connect_connection() {
        let env = ffx_config::test_env()
            .runtime_config(keys::TARGET_CONNECT_TIMEOUT_SECS, 0.05)
            .build()
            .unwrap();
        let (resolution, _) = fake_rcs_resolution(None, fake_identity("a-node", "SER123"));
        let conn = resolution.get_connection(&env.context).await.unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;

        assert!(!conn.is_terminated());
        assert!(resolution.is_usable().await);
        assert!(Arc::ptr_eq(&conn, &resolution.get_connection(&env.context).await.unwrap()));
        let rcs = conn.rcs_proxy().await.unwrap();
        assert_eq!(
            rcs.identify_host().await.unwrap().unwrap().serial_number.as_deref(),
            Some("SER123")
        );
    }

    #[fuchsia::test]
    async fn test_get_connection_timeout_reaps_ssh_child_on_stalled_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let priv_key_path = tmp.path().join("fake_key");
        std::fs::write(&priv_key_path, "fake").unwrap();

        // Stalled during identity verification after FDomain ack: dropping the connection aborts
        // the FidlPipe task and kills/reaps the underlying ssh child.
        let verify_pid_file = tmp.path().join("verify.pid");
        let verify_pid_str = verify_pid_file.to_str().unwrap();
        let stall_verify_ssh = write_mock_ssh(
            &tmp,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{verify_pid_str}.tmp'\nmv '{verify_pid_str}.tmp' '{verify_pid_str}'\nprintf 'OK\\n'\nexec sleep 3600\n"
            ),
        );
        let verify_env = ffx_config::test_env()
            .runtime_config("ssh.path", stall_verify_ssh.to_str().unwrap())
            .runtime_config("ssh.priv", priv_key_path.to_str().unwrap())
            .runtime_config("ssh.controlmaster.mode", "none")
            .runtime_config(keys::TARGET_CONNECT_TIMEOUT_SECS, 0.05)
            .build()
            .unwrap();
        let addr: SocketAddr = "127.0.0.1:2201".parse().unwrap();
        let connector = SshConnector::new(
            netext::ScopedSocketAddr::from_socket_addr(addr).unwrap(),
            &verify_env.context,
        )
        .unwrap();
        let conn = std::sync::Mutex::new(Some(Connection::new(connector).await.unwrap()));
        let pid = Pid::from_raw(
            std::fs::read_to_string(&verify_pid_file).unwrap().trim().parse::<i32>().unwrap(),
        );
        let mut verify_resolution =
            Resolution::mock(move || Ok(conn.lock().unwrap().take().unwrap()));
        verify_resolution.expected_query = Some(TargetInfoQuery::Id("SER123".into()));

        let err = verify_resolution.get_connection(&verify_env.context).await.unwrap_err();
        assert!(
            matches!(
                &err,
                crate::FfxTargetCrateError::Knock(crate::KnockError::NonCritical(
                    crate::KnockNonCriticalError::Timeout { .. }
                ))
            ),
            "{err:?}"
        );
        assert!(!verify_resolution.is_usable().await);
        // `FidlPipe::drop` aborts its local task; yield so Tokio drops the task and `SshConnector`.
        for _ in 0..10 {
            if kill(pid, None) == Err(Errno::ESRCH) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(kill(pid, None), Err(Errno::ESRCH), "ssh child {pid} still exists or is zombie");
        assert_eq!(
            waitpid(pid, Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD),
            "ssh child {pid} was not reaped"
        );
    }
    #[fuchsia::test]
    async fn test_usb_connect_error_to_non_fatal_command_error() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_socket = temp_dir.path().join("missing_usb.sock");
        let test_env = ffx_config::test_env()
            .user_config(keys::USB_ENABLED, serde_json::json!(true))
            .user_config("connectivity.usb_driver_autostart", serde_json::json!(false))
            .user_config(
                usb_driver_api::CONFIG_USB_SOCKET_PATH,
                serde_json::json!(missing_socket.to_string_lossy()),
            )
            .build()
            .unwrap();
        let handle = TargetHandle {
            node_name: Some("usb-target".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![addr::TargetAddr::UsbCtx(4)],
                serial: None,
            },
            manual: false,
        };
        let resolution = Resolution::from_target_handle(handle).unwrap();
        let err = resolution.get_connection(&test_env.context).await.unwrap_err();
        assert!(err.into_command_error().downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_lookup_discovery_cache_skips_non_product_targets_as_miss() {
        let dir = tempfile::tempdir().unwrap();
        let test_env = ffx_config::test_env()
            .user_config(
                ffx_config::keys::DISCOVERY_CACHE_DIR_CONFIG,
                serde_json::json!(dir.path().to_str().unwrap()),
            )
            .build()
            .unwrap();
        let cache_file = crate::cache::get_discovery_cache_file(&test_env.context).unwrap();

        let mut fastboot_target = TargetInfo::default();
        fastboot_target.nodename = Some("fb-node".to_string());
        fastboot_target.target_state = info::TargetState::Fastboot;
        fastboot_target.addresses = vec!["192.168.1.50:22".parse::<SocketAddr>().unwrap().into()];
        crate::cache::Cache::new(vec![fastboot_target]).save(&cache_file).unwrap();

        let query = TargetInfoQuery::try_from("fb-node").unwrap();
        assert!(lookup_discovery_cache(&query, true, &test_env.context).await.is_none());
    }

    #[fuchsia::test]
    async fn test_short_circuit_stream_waits_for_all_enabled_transports_on_nodename() {
        let mdns_addr: TargetAddr = "[fe80::1%1]:22".parse().unwrap();
        let usb_addr = TargetAddr::UsbCtx(3);
        let mdns_handle = TargetHandle {
            node_name: Some("target-a".to_string()),
            state: discovery::TargetState::Product { addrs: vec![mdns_addr.clone()], serial: None },
            manual: false,
        };
        let usb_handle = TargetHandle {
            node_name: Some("target-a".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![usb_addr.clone()],
                serial: Some("SER123".to_string()),
            },
            manual: false,
        };
        // Add a trailing event after both transports have reported; the stream should
        // short-circuit as soon as both MDNS and USB_VSOCK have emitted a handle.
        let trailing_handle = TargetHandle {
            node_name: Some("target-a".to_string()),
            state: discovery::TargetState::Product { addrs: vec![mdns_addr], serial: None },
            manual: false,
        };
        let inner_stream = futures::stream::iter(vec![
            TargetEvent::Added(mdns_handle.clone()),
            TargetEvent::Added(usb_handle.clone()),
            TargetEvent::Added(trailing_handle),
        ]);
        let sources = DiscoverySources::MDNS | DiscoverySources::USB_VSOCK;
        let query = TargetInfoQuery::NodenameOrId("target-a".to_string());
        let results: Vec<TargetHandle> =
            short_circuit_stream_by_sources(inner_stream, query, sources, false).collect().await;
        assert_eq!(results, vec![mdns_handle, usb_handle]);
    }

    #[fuchsia::test]
    async fn test_short_circuit_stream_single_transport_short_circuits_immediately() {
        let usb_handle1 = TargetHandle {
            node_name: Some("target-a".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(3)],
                serial: Some("SER123".to_string()),
            },
            manual: false,
        };
        let usb_handle2 = TargetHandle {
            node_name: Some("target-a".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(4)],
                serial: Some("SER123".to_string()),
            },
            manual: false,
        };
        let inner_stream = futures::stream::iter(vec![
            TargetEvent::Added(usb_handle1.clone()),
            TargetEvent::Added(usb_handle2),
        ]);
        let sources = DiscoverySources::USB_VSOCK;
        let query = TargetInfoQuery::NodenameOrId("target-a".to_string());
        let results: Vec<TargetHandle> =
            short_circuit_stream_by_sources(inner_stream, query, sources, false).collect().await;
        assert_eq!(results, vec![usb_handle1]);
    }

    #[fuchsia::test]
    async fn test_discover_matching_targets_waits_for_manual_target_when_discovery_empty() {
        struct DelayedManualTargetResolver {
            manual_addr: SocketAddr,
        }

        impl TargetResolver for DelayedManualTargetResolver {
            async fn discovered_targets(
                &self,
                _query: TargetInfoQuery,
            ) -> Result<Vec<TargetHandle>> {
                Ok(vec![])
            }

            async fn try_resolve_manual_target(
                &self,
                name: &str,
                _ctx: &EnvironmentContext,
            ) -> Result<Option<Resolution>> {
                fuchsia_async::Timer::new(Duration::from_millis(10)).await;
                if name == "manual-node" {
                    Ok(Some(Resolution::from_addr(self.manual_addr)))
                } else {
                    Ok(None)
                }
            }
        }

        let test_env = ffx_config::test_env().build().unwrap();
        let sa: SocketAddr = "10.128.16.178:22".parse().unwrap();
        let resolver = DelayedManualTargetResolver { manual_addr: sa };
        let query = TargetInfoQuery::NodenameOrId("manual-node".to_string());
        let res =
            resolver.resolve_single_target(&query, false, &test_env.context, None).await.unwrap();
        assert_eq!(res.addr().unwrap(), sa);
    }

    #[fuchsia::test]
    async fn test_discover_matching_targets_skips_manual_probe_for_empty_nodename() {
        let test_env = ffx_config::test_env().build().unwrap();
        for query in
            [TargetInfoQuery::Nodename(String::new()), TargetInfoQuery::NodenameOrId(String::new())]
        {
            let mut resolver = MockTargetResolver::new();
            resolver.expect_try_resolve_manual_target().times(0);
            resolver.expect_discovered_targets().times(1).returning(|_| Ok(vec![]));
            let results =
                resolver.discover_matching_targets(&query, &test_env.context, None).await.unwrap();
            assert!(results.is_empty(), "query={query:?}");
        }
    }

    impl Resolution {
        pub(crate) fn set_from_cache_for_test(&self, from_cache: bool) {
            self.from_cache.store(from_cache, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub(crate) type FakeIdentity =
        std::result::Result<rcs_fidl::IdentifyHostResponse, rcs_fidl::IdentifyHostError>;

    #[derive(Clone)]
    pub(crate) enum FakeIdentify {
        Respond(FakeIdentity),
        DropResponder,
        Stall,
    }

    pub(crate) struct FakeRcsCounts {
        opens: Arc<std::sync::atomic::AtomicUsize>,
        identify_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeRcsCounts {
        pub(crate) fn opens(&self) -> usize {
            self.opens.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(crate) fn identify_calls(&self) -> usize {
            self.identify_calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    pub(crate) fn fake_identity(nodename: &str, serial: &str) -> FakeIdentify {
        FakeIdentify::Respond(Ok(rcs_fidl::IdentifyHostResponse {
            nodename: Some(nodename.into()),
            serial_number: Some(serial.into()),
            ..Default::default()
        }))
    }

    // Returns a `Connection` whose target is a fake RCS that answers IdentifyHost according to
    // `identify`, along with counters for RCS proxy opens and IdentifyHost calls.
    pub(crate) fn fake_rcs_connection(identify: FakeIdentify) -> (Connection, FakeRcsCounts) {
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let identify_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let open_counter = Arc::clone(&opens);
        let identify_counter = Arc::clone(&identify_calls);
        let scope = fuchsia_async::Scope::new();
        let client = fdomain_local::local_client(move |channel| {
            let (identify, open_counter, identify_counter) =
                (identify.clone(), Arc::clone(&open_counter), Arc::clone(&identify_counter));
            let conn_scope = scope.to_handle();
            scope.spawn(async move {
                let mut open_reqs = fdomain_client::fidl::ServerEnd::<
                    fdomain_fuchsia_io::DirectoryMarker,
                >::new(channel)
                .into_stream();
                while let Some(Ok(fdomain_fuchsia_io::DirectoryRequest::Open { object, .. })) =
                    open_reqs.next().await
                {
                    open_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut requests = fdomain_client::fidl::ServerEnd::<
                        rcs_fidl::RemoteControlMarker,
                    >::new(object)
                    .into_stream();
                    let (identify, identify_counter) =
                        (identify.clone(), Arc::clone(&identify_counter));
                    conn_scope.spawn(async move {
                        let mut stalled = Vec::new();
                        while let Some(Ok(rcs_fidl::RemoteControlRequest::IdentifyHost {
                            responder,
                        })) = requests.next().await
                        {
                            identify_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            match &identify {
                                FakeIdentify::Respond(res) => {
                                    responder.send(res.as_ref().map_err(|e| *e)).unwrap();
                                }
                                FakeIdentify::DropResponder => {}
                                FakeIdentify::Stall => stalled.push(responder),
                            }
                        }
                    });
                }
            });
        });
        (Connection::from_fdomain_client(client), FakeRcsCounts { opens, identify_calls })
    }

    // Returns a resolution of `query` backed by `fake_rcs_connection(identify)`.
    pub(crate) fn fake_rcs_resolution(
        query: Option<&str>,
        identify: FakeIdentify,
    ) -> (Resolution, FakeRcsCounts) {
        let (conn, counts) = fake_rcs_connection(identify);
        let conn = std::sync::Mutex::new(Some(conn));
        let mut resolution = Resolution::mock(move || Ok(conn.lock().unwrap().take().unwrap()));
        resolution.expected_query = query.map(|q| TargetInfoQuery::try_from(q).unwrap());
        (resolution, counts)
    }

    // Connects a resolution from `fake_rcs_resolution`.
    async fn connect_to_fake_rcs(
        context: &EnvironmentContext,
        query: Option<&str>,
        identity: FakeIdentify,
    ) -> (Resolution, std::result::Result<Arc<Connection>, crate::FfxTargetCrateError>, FakeRcsCounts)
    {
        let (resolution, counts) = fake_rcs_resolution(query, identity);
        let res = resolution.get_connection(context).await;
        (resolution, res, counts)
    }

    #[fuchsia::test]
    async fn test_identity_matches() {
        let identify = |nodename: Option<&str>, serial: Option<&str>| IdentifyHostResponse {
            nodename: nodename.map(Into::into),
            serial_number: serial.map(Into::into),
            ..Default::default()
        };
        let defaults = identify(Some(DEFAULT_NODENAME), Some(DEFAULT_SERIAL_NUMBER));
        let empty = identify(Some(""), Some(""));
        for (query, expected_serial, identify, want) in [
            ("id:SER123", None, identify(Some("my-node"), Some("SER123")), true),
            ("id:SER123", None, identify(Some("my-node"), Some("SER999")), false),
            ("id:SER123", None, identify(Some("my-node"), None), true),
            ("id:SER123", None, identify(Some("my-node"), Some("")), true),
            ("id:SER123", None, defaults.clone(), true),
            // Explicit `id:` queries ignore `expected_serial` and check only the queried ID.
            ("id:SER123", Some("SER999"), identify(Some("my-node"), Some("SER999")), false),
            ("my-node", None, identify(Some("my-node"), Some("SER123")), true),
            ("my-node", None, identify(Some("other-node"), None), false),
            ("my-node", None, identify(None, Some("SER123")), false),
            // A query without the `id:` prefix may also name a serial number.
            ("SER123", None, identify(Some("my-node"), Some("SER123")), true),
            ("my-node", None, identify(None, None), true),
            ("my-node", None, defaults.clone(), true),
            ("my-node", None, empty.clone(), true),
            // A symbolic name resolved via a handle with an authoritative serial (such as a GCE
            // instance whose advertised name differs from the guest's MAC-derived nodename)
            // matches when the reported serial agrees, and rejects mismatched or missing serials.
            (
                "gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), Some("GC-12345")),
                true,
            ),
            ("gce-vm-1", Some("GC-12345"), identify(None, Some("GC-12345")), true),
            (
                "gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), Some("GC-99999")),
                false,
            ),
            ("gce-vm-1", Some("GC-12345"), identify(Some("fuchsia-4201-0a80-0002"), None), false),
            (
                "gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), Some("")),
                false,
            ),
            (
                "gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), Some(DEFAULT_SERIAL_NUMBER)),
                false,
            ),
            // Without an expected serial, a mismatched nodename is still rejected.
            ("gce-vm-1", None, identify(Some("fuchsia-4201-0a80-0002"), Some("GC-12345")), false),
            // Empty or default expected serials are not authoritative.
            ("gce-vm-1", Some(""), identify(Some("other-node"), Some("")), false),
            (
                "gce-vm-1",
                Some(DEFAULT_SERIAL_NUMBER),
                identify(Some("other-node"), Some(DEFAULT_SERIAL_NUMBER)),
                false,
            ),
            // When the reported nodename already matches the query (for example, a restarted
            // emulator reusing its nodename with a new or omitted serial), fall through to
            // `query.match_description` and accept it.
            ("my-node", Some("SER123"), identify(Some("my-node"), Some("SER999")), true),
            ("my-node", Some("SER123"), identify(Some("my-node"), None), true),
            ("my-node", Some("SER123"), identify(Some("my-node"), Some("")), true),
            (
                "my-node",
                Some("SER123"),
                identify(Some("my-node"), Some(DEFAULT_SERIAL_NUMBER)),
                true,
            ),
            // Explicit `name:<nodename>` queries check nodename only (not serial), treat a missing
            // or default live nodename as consistent when no authoritative `expected_serial`
            // conflicts, and accept a matching authoritative `expected_serial` when the live
            // nodename differs.
            ("name:my-node", None, identify(Some("my-node"), Some("SER123")), true),
            ("name:my-node", None, identify(Some("other-node"), None), false),
            ("name:SER123", None, identify(Some("my-node"), Some("SER123")), false),
            ("name:my-node", None, identify(None, Some("SER123")), true),
            ("name:my-node", None, identify(Some(""), Some("SER123")), true),
            ("name:my-node", None, identify(Some(DEFAULT_NODENAME), Some("SER123")), true),
            ("name:my-node", None, defaults.clone(), true),
            ("name:my-node", None, empty.clone(), true),
            (
                "name:gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), Some("GC-12345")),
                true,
            ),
            (
                "name:gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), Some("GC-99999")),
                false,
            ),
            (
                "name:gce-vm-1",
                Some("GC-12345"),
                identify(Some("fuchsia-4201-0a80-0002"), None),
                false,
            ),
            ("name:gce-vm-1", Some(""), identify(Some("other-node"), Some("")), false),
            (
                "name:gce-vm-1",
                Some(DEFAULT_SERIAL_NUMBER),
                identify(Some("other-node"), Some(DEFAULT_SERIAL_NUMBER)),
                false,
            ),
            ("name:gce-vm-1", Some("GC-12345"), identify(None, Some("GC-99999")), false),
            ("name:gce-vm-1", Some("GC-12345"), identify(Some(""), Some("GC-99999")), false),
            (
                "name:gce-vm-1",
                Some("GC-12345"),
                identify(Some(DEFAULT_NODENAME), Some("GC-99999")),
                false,
            ),
            ("name:gce-vm-1", Some("GC-12345"), identify(None, Some("GC-12345")), true),
            ("name:gce-vm-1", Some("GC-12345"), identify(None, None), true),
            ("name:gce-vm-1", Some("GC-12345"), empty.clone(), true),
            ("name:gce-vm-1", Some("GC-12345"), defaults.clone(), true),
            ("name:my-node", Some(""), identify(None, Some("SER123")), true),
            ("name:my-node", Some(DEFAULT_SERIAL_NUMBER), identify(None, Some("SER123")), true),
        ] {
            let matches = identity_matches(
                &TargetInfoQuery::try_from(query).unwrap(),
                expected_serial,
                &identify,
            );
            assert_eq!(
                matches, want,
                "query {query:?}, expected_serial {expected_serial:?}, target reports {identify:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_get_connection_nodename_identity_verification() {
        let env = ffx_config::test_init().unwrap();

        let (mut resolution, _) = fake_rcs_resolution(
            Some("name:gce-vm-1"),
            fake_identity("fuchsia-4201-0a80-0002", "GC-12345"),
        );
        resolution.expected_serial = Some("GC-12345".into());
        resolution.get_connection(&env.context).await.unwrap();
        assert!(resolution.is_usable().await);

        let (mut resolution, _) = fake_rcs_resolution(
            Some("name:gce-vm-1"),
            fake_identity("fuchsia-4201-0a80-0002", "GC-WRONG"),
        );
        resolution.expected_serial = Some("GC-12345".into());
        let err = resolution.get_connection(&env.context).await.unwrap_err();
        assert!(
            matches!(
                err,
                crate::FfxTargetCrateError::Resolution(
                    crate::error::TargetResolutionError::IdentityMismatch {
                        ref expected_query,
                        ..
                    }
                ) if expected_query == "name:gce-vm-1"
            ),
            "got {err:?}"
        );
        assert!(!resolution.is_usable().await);
    }

    #[fuchsia::test]
    async fn test_get_connection_accepts_discovered_serial_when_nodename_differs() {
        let env = ffx_config::test_init().unwrap();
        let (mut resolution, counts) = fake_rcs_resolution(
            Some("gce-vm-1"),
            fake_identity("fuchsia-4201-0a80-0002", "GC-12345"),
        );
        resolution.expected_serial = Some("GC-12345".into());

        let conn = resolution.get_connection(&env.context).await.unwrap();
        assert!(resolution.is_usable().await);
        let identity = resolution.identify(&env.context).await.unwrap();
        assert_eq!(identity.nodename.as_deref(), Some("fuchsia-4201-0a80-0002"));
        assert_eq!(identity.serial_number.as_deref(), Some("GC-12345"));
        assert_eq!(counts.identify_calls(), 1);
        let rcs = conn.rcs_proxy().await.unwrap();
        assert!(rcs.into_channel().is_ok());
        assert_eq!(counts.opens(), 1);
    }

    #[fuchsia::test]
    async fn test_get_connection_rejects_mismatched_serial_when_nodename_differs() {
        let env = ffx_config::test_init().unwrap();
        let (mut resolution, _) = fake_rcs_resolution(
            Some("gce-vm-1"),
            fake_identity("fuchsia-4201-0a80-0002", "GC-WRONG"),
        );
        resolution.expected_serial = Some("GC-12345".into());

        let err = resolution.get_connection(&env.context).await.unwrap_err();
        match &err {
            crate::FfxTargetCrateError::Resolution(
                crate::error::TargetResolutionError::IdentityMismatch {
                    expected_query,
                    target_spec,
                    actual_nodename,
                    actual_serial,
                },
            ) => {
                assert_eq!(expected_query, "gce-vm-1");
                assert_eq!(target_spec, "mock_target");
                assert_eq!(actual_nodename.as_deref(), Some("fuchsia-4201-0a80-0002"));
                assert_eq!(actual_serial.as_deref(), Some("GC-WRONG"));
            }
            other => panic!("expected IdentityMismatch, got {other:?}"),
        }
        assert!(!resolution.is_usable().await);
    }

    #[fuchsia::test]
    async fn test_get_connection_rejects_a_different_target() {
        let env = ffx_config::test_init().unwrap();
        let (resolution, res, _) =
            connect_to_fake_rcs(&env.context, Some("id:SER123"), fake_identity("a-node", "SER999"))
                .await;
        let err = res.unwrap_err();
        match &err {
            crate::FfxTargetCrateError::Resolution(
                crate::error::TargetResolutionError::IdentityMismatch {
                    expected_query,
                    target_spec,
                    actual_nodename,
                    actual_serial,
                },
            ) => {
                assert_eq!(expected_query, "id:SER123");
                assert_eq!(target_spec, "mock_target");
                assert_eq!(actual_nodename.as_deref(), Some("a-node"));
                assert_eq!(actual_serial.as_deref(), Some("SER999"));
            }
            other => panic!("expected IdentityMismatch, got {other:?}"),
        }
        assert!(!resolution.is_usable().await);
        // The user has to act on a mismatch: connecting to the same address again cannot fix it.
        let err = err.into_command_error();
        assert!(matches!(err, ffx_command_error::Error::User(_)), "{err:?}");
        assert!(err.downcast_non_fatal().is_err());
    }

    #[fuchsia::test]
    async fn test_get_connection_accepts_the_target_and_remembers_its_identity() {
        let env = ffx_config::test_init().unwrap();
        let (resolution, res, counts) =
            connect_to_fake_rcs(&env.context, Some("id:SER123"), fake_identity("a-node", "SER123"))
                .await;
        let conn = res.unwrap();
        let identity = resolution.identify(&env.context).await.unwrap();
        assert_eq!(identity.serial_number.as_deref(), Some("SER123"));
        assert_eq!(counts.identify_calls(), 1);
        // Subsequent callers (such as RemoteControlProxyHolder or fuchsia-controller) reuse the
        // RCS proxy opened during identity verification with exclusive ownership.
        let rcs = conn.rcs_proxy().await.unwrap();
        assert_eq!(
            rcs.identify_host().await.unwrap().unwrap().serial_number.as_deref(),
            Some("SER123")
        );
        assert!(rcs.into_channel().is_ok());
        assert_eq!(counts.opens(), 1);
    }

    #[fuchsia::test]
    async fn test_identify_that_connects_asks_only_once() {
        let env = ffx_config::test_init().unwrap();
        let (resolution, counts) =
            fake_rcs_resolution(Some("id:SER123"), fake_identity("a-node", "SER123"));
        let identity = resolution.identify(&env.context).await.unwrap();
        assert_eq!(identity.serial_number.as_deref(), Some("SER123"));
        assert_eq!(counts.opens(), 1);
        assert_eq!(counts.identify_calls(), 1);
    }

    #[fuchsia::test]
    async fn test_identify_without_symbolic_query_hands_off_rcs_proxy() {
        let env = ffx_config::test_init().unwrap();
        let (resolution, counts) = fake_rcs_resolution(None, fake_identity("a-node", "SER123"));
        let identity = resolution.identify(&env.context).await.unwrap();
        assert_eq!(identity.serial_number.as_deref(), Some("SER123"));
        assert_eq!(counts.identify_calls(), 1);

        // Subsequent `rcs_proxy()` reuses the proxy opened by `identify()` with exclusive
        // ownership.
        let conn = resolution.get_connection(&env.context).await.unwrap();
        let rcs = conn.rcs_proxy().await.unwrap();
        assert_eq!(
            rcs.identify_host().await.unwrap().unwrap().serial_number.as_deref(),
            Some("SER123")
        );
        assert!(rcs.into_channel().is_ok());
        assert_eq!(counts.opens(), 1);
    }

    #[fuchsia::test]
    async fn test_identify_domain_error_still_hands_off_rcs_proxy() {
        let env = ffx_config::test_init().unwrap();
        let identity =
            FakeIdentify::Respond(Err(rcs_fidl::IdentifyHostError::ListInterfacesFailed));
        let (resolution, counts) = fake_rcs_resolution(None, identity);
        assert!(matches!(
            resolution.identify(&env.context).await,
            Err(crate::FfxTargetCrateError::IdentifyHost(
                rcs_fidl::IdentifyHostError::ListInterfacesFailed
            ))
        ));

        let conn = resolution.get_connection(&env.context).await.unwrap();
        let rcs = conn.rcs_proxy().await.unwrap();
        assert!(rcs.identify_host().await.unwrap().is_err());
        assert!(rcs.into_channel().is_ok());
        assert_eq!(counts.opens(), 1);
    }

    #[fuchsia::test]
    async fn test_get_connection_does_not_identify_without_a_symbolic_query() {
        let env = ffx_config::test_init().unwrap();
        let (_, res, counts) =
            connect_to_fake_rcs(&env.context, None, fake_identity("a-node", "SER999")).await;
        res.unwrap();
        assert_eq!(counts.identify_calls(), 0);
    }

    #[fuchsia::test]
    async fn test_get_connection_accepts_a_target_that_cannot_identify_itself() {
        let env = ffx_config::test_init().unwrap();
        let identity =
            FakeIdentify::Respond(Err(rcs_fidl::IdentifyHostError::ListInterfacesFailed));
        let (resolution, res, counts) =
            connect_to_fake_rcs(&env.context, Some("id:SER123"), identity).await;
        let conn = res.unwrap();
        assert!(resolution.is_usable().await);
        // Even when IdentifyHost fails with a domain error, the opened RCS proxy is still handed
        // off to the next caller without opening a second one.
        let rcs = conn.rcs_proxy().await.unwrap();
        assert!(rcs.identify_host().await.unwrap().is_err());
        assert_eq!(counts.opens(), 1);
    }

    #[fuchsia::test]
    async fn test_get_connection_can_be_retried_when_identify_host_closes_channel() {
        let env = ffx_config::test_init().unwrap();
        let (_, res, _) =
            connect_to_fake_rcs(&env.context, Some("id:SER123"), FakeIdentify::DropResponder).await;
        assert!(res.unwrap_err().into_command_error().downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_get_connection_times_out_when_identify_host_stalls() {
        let env =
            ffx_config::test_env().runtime_config(CONFIG_TARGET_SSH_TIMEOUT, 10).build().unwrap();
        // The timeout also covers opening the RCS proxy, so on a slow or loaded host it may fire
        // before the fake receives IdentifyHost. Only check what holds either way.
        let (_, res, _) =
            connect_to_fake_rcs(&env.context, Some("id:SER123"), FakeIdentify::Stall).await;
        let err = res.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:?}");
        assert!(err.into_command_error().downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_get_connection_can_be_retried_when_rcs_proxy_fails() {
        let env = ffx_config::test_init().unwrap();
        let conn = std::sync::Mutex::new(Some(Connection::from_fdomain_client(
            fdomain_local::local_client_empty(),
        )));
        let mut resolution = Resolution::mock(move || Ok(conn.lock().unwrap().take().unwrap()));
        resolution.expected_query = Some(TargetInfoQuery::Id("SER123".into()));

        let err = resolution.get_connection(&env.context).await.unwrap_err();
        assert!(err.into_command_error().downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_get_connection_times_out_when_rcs_proxy_stalls() {
        struct PendingReader;
        impl tokio::io::AsyncRead for PendingReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }
        }

        #[derive(Debug)]
        struct StallingConnector;
        impl crate::TransportConnector for StallingConnector {
            const CONNECTION_TYPE: &'static str = "stalling";
            async fn connect(
                &mut self,
            ) -> Result<crate::TargetConnection, crate::TargetConnectionError> {
                let (_, errors) = async_channel::unbounded();
                Ok(crate::TargetConnection::FDomain(crate::FDomainConnection {
                    output: Box::new(tokio::io::BufReader::new(PendingReader)),
                    input: Box::new(tokio::io::sink()),
                    errors,
                    main_task: None,
                }))
            }
        }

        let env =
            ffx_config::test_env().runtime_config(CONFIG_TARGET_SSH_TIMEOUT, 10).build().unwrap();
        let conn = std::sync::Mutex::new(Some(Connection::new(StallingConnector).await.unwrap()));
        let mut resolution = Resolution::mock(move || Ok(conn.lock().unwrap().take().unwrap()));
        resolution.expected_query = Some(TargetInfoQuery::Id("SER123".into()));

        let err = resolution.get_connection(&env.context).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:?}");
        assert!(err.into_command_error().downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_only_symbolic_queries_expect_an_identity() {
        let env = ffx_config::test_init().unwrap();
        let (sa, addr_spec) = get_addr_and_spec();
        for (query, handle_serial, want_query, want_serial) in [
            (
                TargetInfoQuery::Id("SER123".into()),
                Some("SER123"),
                Some(TargetInfoQuery::Id("SER123".into())),
                None,
            ),
            (
                TargetInfoQuery::NodenameOrId("foo".into()),
                Some("SER123"),
                Some(TargetInfoQuery::NodenameOrId("foo".into())),
                Some("SER123".to_string()),
            ),
            // Serial-less or non-authoritative handles keep `expected_serial` unset.
            (
                TargetInfoQuery::NodenameOrId("foo".into()),
                None,
                Some(TargetInfoQuery::NodenameOrId("foo".into())),
                None,
            ),
            (
                TargetInfoQuery::NodenameOrId("foo".into()),
                Some(""),
                Some(TargetInfoQuery::NodenameOrId("foo".into())),
                None,
            ),
            (
                TargetInfoQuery::NodenameOrId("foo".into()),
                Some(DEFAULT_SERIAL_NUMBER),
                Some(TargetInfoQuery::NodenameOrId("foo".into())),
                None,
            ),
            // An unannotated serial query narrows to `Id(...)` so missing system serials match.
            (
                TargetInfoQuery::NodenameOrId("SER123".into()),
                Some("SER123"),
                Some(TargetInfoQuery::Id("SER123".into())),
                None,
            ),
            (
                TargetInfoQuery::Nodename("foo".into()),
                Some("SER123"),
                Some(TargetInfoQuery::Nodename("foo".into())),
                Some("SER123".to_string()),
            ),
            (
                TargetInfoQuery::Nodename("foo".into()),
                None,
                Some(TargetInfoQuery::Nodename("foo".into())),
                None,
            ),
            (
                TargetInfoQuery::Nodename("foo".into()),
                Some(""),
                Some(TargetInfoQuery::Nodename("foo".into())),
                None,
            ),
            (
                TargetInfoQuery::Nodename("foo".into()),
                Some(DEFAULT_SERIAL_NUMBER),
                Some(TargetInfoQuery::Nodename("foo".into())),
                None,
            ),
            // A handle whose nodename does not match `Nodename` must not promote its serial.
            (
                TargetInfoQuery::Nodename("other".into()),
                Some("SER123"),
                Some(TargetInfoQuery::Nodename("other".into())),
                None,
            ),
            (TargetInfoQuery::First, Some("SER123"), None, None),
            (addr_spec, Some("SER123"), None, None),
        ] {
            let mut resolver = MockTargetResolver::new();
            resolver.expect_try_resolve_manual_target().returning(|_, _| Ok(None));
            let serial = handle_serial.map(str::to_owned);
            resolver.expect_discovered_targets().returning(move |_| {
                Ok(vec![TargetHandle {
                    node_name: Some("foo".into()),
                    state: discovery::TargetState::Product {
                        addrs: vec![sa.into()],
                        serial: serial.clone(),
                    },
                    manual: false,
                }])
            });
            let resolution =
                resolver.resolve_target_address(&query, false, &env.context, None).await.unwrap();
            assert_eq!(resolution.expected_query, want_query, "{query:?} ({handle_serial:?})");
            assert_eq!(resolution.expected_serial, want_serial, "{query:?} ({handle_serial:?})");
        }
    }
    #[fuchsia::test]
    async fn test_match_target_infos_to_resolutions_narrows_unannotated_serial() {
        let (sa, _) = get_addr_and_spec();
        let target = TargetInfo {
            nodename: Some("foo".into()),
            serial_number: Some("SER123".into()),
            target_state: info::TargetState::Product,
            addresses: vec![sa.into()],
            ..Default::default()
        };
        let resolutions = match_target_infos_to_resolutions(
            vec![target.clone()],
            &TargetInfoQuery::NodenameOrId("SER123".into()),
        );
        assert_eq!(resolutions.len(), 1);
        assert_eq!(resolutions[0].expected_query, Some(TargetInfoQuery::Id("SER123".into())));
        assert_eq!(resolutions[0].expected_serial, None);
        // Matching by nodename preserves the target's authoritative serial number.
        let resolutions = match_target_infos_to_resolutions(
            vec![target.clone()],
            &TargetInfoQuery::NodenameOrId("foo".into()),
        );
        assert_eq!(resolutions.len(), 1);
        assert_eq!(
            resolutions[0].expected_query,
            Some(TargetInfoQuery::NodenameOrId("foo".into()))
        );
        assert_eq!(resolutions[0].expected_serial.as_deref(), Some("SER123"));
        // Targets whose nodename also matches keep `NodenameOrId`.
        let same_name = TargetInfo { nodename: Some("SER123".into()), ..target };
        let resolutions = match_target_infos_to_resolutions(
            vec![same_name],
            &TargetInfoQuery::NodenameOrId("SER123".into()),
        );
        assert_eq!(
            resolutions[0].expected_query,
            Some(TargetInfoQuery::NodenameOrId("SER123".into()))
        );
        assert_eq!(resolutions[0].expected_serial.as_deref(), Some("SER123"));
    }

    fn unreachable_error() -> crate::FfxTargetCrateError {
        crate::KnockError::NonCritical(crate::KnockNonCriticalError::RcsKnockFailed {
            detail: "timeout".into(),
        })
        .into()
    }

    #[fuchsia::test]
    async fn test_explain_unreachable_names_the_registered_query_in_strict_mode() {
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        let mut resolution = Resolution::mock(|| unreachable!());
        resolution.expected_query = Some(TargetInfoQuery::try_from("id:SER123").unwrap());

        let err = resolution.explain_unreachable(unreachable_error(), &strict_ctx);
        // Callers that wait for a rebooting target retry on non-critical knock errors.
        assert!(
            matches!(
                &err,
                crate::FfxTargetCrateError::Knock(crate::KnockError::NonCritical(
                    crate::KnockNonCriticalError::RegisteredTargetUnreachable { query, .. }
                )) if query == "id:SER123"
            ),
            "{err:?}"
        );
        let err = err.into_command_error();
        assert!(err.to_string().contains("Cannot reach 'id:SER123' at mock_target"), "{err}");
        assert!(err.downcast_non_fatal().is_ok());
    }

    #[fuchsia::test]
    async fn test_explain_unreachable_keeps_other_errors() {
        let env = ffx_config::test_init().unwrap();
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        let mut symbolic = Resolution::mock(|| unreachable!());
        symbolic.expected_query = Some(TargetInfoQuery::try_from("id:SER123").unwrap());
        let direct = Resolution::mock(|| unreachable!());

        for (resolution, err, context) in [
            // Non-strict symbolic queries are not resolved from the registry.
            (&symbolic, unreachable_error(), &env.context),
            // Direct addresses were not looked up, so there is nothing to explain.
            (&direct, unreachable_error(), &strict_ctx),
            // Only failures to reach the target are explained.
            (&symbolic, crate::error::TargetResolutionError::UsbDisabled.into(), &strict_ctx),
        ] {
            let err = resolution.explain_unreachable(err, context);
            assert!(
                !matches!(
                    err,
                    crate::FfxTargetCrateError::Knock(crate::KnockError::NonCritical(
                        crate::KnockNonCriticalError::RegisteredTargetUnreachable { .. }
                    ))
                ),
                "{err:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_transport_config_filter_discovery_sources() {
        let usb_disabled_env = ffx_config::test_env()
            .runtime_config(keys::USB_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let usb_disabled = TransportConfig::from_context(&usb_disabled_env.context);
        let filtered = usb_disabled.filter_discovery_sources(
            DiscoverySources::all(),
            &TargetInfoQuery::NodenameOrId("dev".to_string()),
        );
        assert!(!filtered.contains(DiscoverySources::USB_VSOCK));
        assert!(!filtered.contains(DiscoverySources::USB_FASTBOOT));
        assert!(filtered.contains(DiscoverySources::MDNS));
        assert!(!filtered.contains(DiscoverySources::UART));

        // Explicit `uart:...` queries keep UART active unless `connectivity.enable_uart=false`.
        let default_env = ffx_config::test_env().build().unwrap();
        let default_cfg = TransportConfig::from_context(&default_env.context);
        let uart_query = TargetInfoQuery::Uart("/dev/ttyUSB0".to_string());
        assert!(
            default_cfg
                .filter_discovery_sources(DiscoverySources::UART, &uart_query)
                .contains(DiscoverySources::UART)
        );

        let uart_disabled_env = ffx_config::test_env()
            .runtime_config(keys::UART_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let uart_disabled = TransportConfig::from_context(&uart_disabled_env.context);
        assert!(
            !uart_disabled
                .filter_discovery_sources(DiscoverySources::UART, &uart_query)
                .contains(DiscoverySources::UART)
        );
    }

    #[fuchsia::test]
    async fn test_discovery_paths_reachable_short_circuit_sources_ignores_stale_usb_socket() {
        let dir = tempfile::tempdir().unwrap();
        let stale_socket = dir.path().join("stale.sock");
        // Bind a Unix datagram socket so a real socket inode exists on disk without ever
        // accepting UnixStream connections (immune to parallel fork() FD-inheritance races).
        let _stale_dgram = std::os::unix::net::UnixDatagram::bind(&stale_socket).unwrap();
        drop(_stale_dgram);
        assert!(stale_socket.exists());

        let paths = DiscoveryPaths { usb_driver_socket: Some(stale_socket), ..Default::default() };
        let reachable = paths
            .reachable_short_circuit_sources(DiscoverySources::MDNS | DiscoverySources::USB_VSOCK);
        assert!(reachable.contains(DiscoverySources::MDNS));
        assert!(!reachable.contains(DiscoverySources::USB_VSOCK));

        let live_socket = dir.path().join("live.sock");
        let _live_listener = std::os::unix::net::UnixListener::bind(&live_socket).unwrap();
        let live_paths =
            DiscoveryPaths { usb_driver_socket: Some(live_socket), ..Default::default() };
        let live_reachable = live_paths
            .reachable_short_circuit_sources(DiscoverySources::MDNS | DiscoverySources::USB_VSOCK);
        assert!(live_reachable.contains(DiscoverySources::MDNS | DiscoverySources::USB_VSOCK));
    }

    #[fuchsia::test]
    async fn test_short_circuit_events_vsock_only_waits_for_mdns_when_vsock_disabled() {
        let vsock_handle = TargetHandle {
            node_name: Some("emu".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![TargetAddr::VSockCtx(3)],
                serial: None,
            },
            manual: false,
        };
        let mdns_handle = TargetHandle {
            node_name: Some("emu".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec!["192.168.1.10:22".parse().unwrap()],
                serial: None,
            },
            manual: false,
        };
        let query = TargetInfoQuery::NodenameOrId("emu".to_string());
        let sources = DiscoverySources::MDNS | DiscoverySources::EMULATOR;

        // With `vsock_enabled = false`, a VSockCtx-only handle must not short-circuit before mDNS.
        let stream_disabled = futures::stream::iter(vec![
            TargetEvent::Added(vsock_handle.clone()),
            TargetEvent::Added(mdns_handle.clone()),
        ]);
        let events_disabled: Vec<TargetEvent> =
            short_circuit_events_by_sources(stream_disabled, query.clone(), sources, false)
                .collect()
                .await;
        assert_eq!(
            events_disabled,
            vec![TargetEvent::Added(vsock_handle.clone()), TargetEvent::Added(mdns_handle.clone())]
        );

        // With `vsock_enabled = true`, the VSockCtx emulator handle short-circuits immediately.
        let stream_enabled = futures::stream::iter(vec![
            TargetEvent::Added(vsock_handle.clone()),
            TargetEvent::Added(mdns_handle),
        ]);
        let events_enabled: Vec<TargetEvent> =
            short_circuit_events_by_sources(stream_enabled, query, sources, true).collect().await;
        assert_eq!(events_enabled, vec![TargetEvent::Added(vsock_handle)]);
    }

    fn build_agent_ownership_env(
        lock_dir: &std::path::Path,
        session_id: Option<&str>,
    ) -> ffx_config::TestEnv {
        let mut builder = ffx_config::test_env()
            .runtime_config(keys::AGENT_TARGET_OWNERSHIP, true)
            .runtime_config(keys::AGENT_LOCK_DIR, lock_dir.to_str().unwrap())
            .env_var("ANTIGRAVITY_AGENT", "1");
        if let Some(id) = session_id {
            builder = builder.env_var("ANTIGRAVITY_CONVERSATION_ID", id);
        }
        builder.build().unwrap()
    }

    #[fuchsia::test]
    async fn test_try_from_env_context_enforces_agent_ownership() {
        let lock_dir = tempfile::tempdir().unwrap();
        let mut env = build_agent_ownership_env(lock_dir.path(), Some("session-a"));

        // Explicit `id:<unclaimed>`, empty/default `id:`, and direct addresses fail before
        // discovery is invoked.
        for spec in [
            "id:",
            "serial:",
            "id:fuchsia-default-serial-number",
            "id:SER123",
            "127.0.0.1:8022",
            "usb:cid:3",
            "vsock:cid:7",
            "uart:/dev/ttyUSB0",
        ] {
            env.context.override_target_specifier(&Some(spec.to_string()));
            let mut uncalled_resolver = MockTargetResolver::new();
            uncalled_resolver.expect_discovered_targets().times(0);
            uncalled_resolver.expect_try_resolve_manual_target().times(0);
            let err = Resolution::try_from_env_context_with_resolver(
                &uncalled_resolver,
                &env.context,
                false,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ffx_command_error::Error::User(_)), "spec={spec}: {err:?}");
        }

        // Default (`None`) or nodename queries resolve via discovery and check the resolved serial.
        for spec in [None, Some("node-a".to_string())] {
            env.context.override_target_specifier(&spec);
            let mut resolver = MockTargetResolver::new();
            if spec.is_some() {
                resolver.expect_try_resolve_manual_target().returning(|_, _| Ok(None));
            }
            resolver.expect_discovered_targets().times(1).return_once(|_| {
                Ok(vec![TargetHandle {
                    node_name: Some("node-a".to_string()),
                    state: discovery::TargetState::Product {
                        addrs: vec!["127.0.0.1:8080".parse().unwrap()],
                        serial: Some("SER123".to_string()),
                    },
                    manual: false,
                }])
            });
            let err =
                Resolution::try_from_env_context_with_resolver(&resolver, &env.context, false)
                    .await
                    .unwrap_err();
            assert!(matches!(err, ffx_command_error::Error::User(_)), "spec={spec:?}: {err:?}");
            assert!(err.to_string().contains("ffx agent claim id:SER123"), "{err}");
        }

        // Serial-less and default-serial discovered targets are rejected.
        for serial in [None, Some(DEFAULT_SERIAL_NUMBER.to_string())] {
            env.context.override_target_specifier(&None);
            let mut serial_less_resolver = MockTargetResolver::new();
            serial_less_resolver.expect_discovered_targets().times(1).return_once(move |_| {
                Ok(vec![TargetHandle {
                    node_name: Some("node-no-serial".to_string()),
                    state: discovery::TargetState::Product {
                        addrs: vec!["127.0.0.1:8080".parse().unwrap()],
                        serial,
                    },
                    manual: false,
                }])
            });
            let err = Resolution::try_from_env_context_with_resolver(
                &serial_less_resolver,
                &env.context,
                false,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("no verifiable serial number"), "{err}");
        }

        // Claiming the target allows resolution by default, nodename, or `id:<serial>`.
        ffx_agent::claim_target(&env.context, "SER123", "session-a").unwrap();
        for spec in [None, Some("node-a".to_string()), Some("id:SER123".to_string())] {
            env.context.override_target_specifier(&spec);
            let mut resolver = MockTargetResolver::new();
            if matches!(spec.as_deref(), Some("node-a")) {
                resolver.expect_try_resolve_manual_target().returning(|_, _| Ok(None));
            }
            resolver.expect_discovered_targets().times(1).return_once(|_| {
                Ok(vec![TargetHandle {
                    node_name: Some("node-a".to_string()),
                    state: discovery::TargetState::Product {
                        addrs: vec!["127.0.0.1:8080".parse().unwrap()],
                        serial: Some("SER123".to_string()),
                    },
                    manual: false,
                }])
            });
            let resolution =
                Resolution::try_from_env_context_with_resolver(&resolver, &env.context, false)
                    .await
                    .unwrap_or_else(|e| {
                        panic!("claimed target should resolve for {spec:?}: {e:?}")
                    });
            assert_eq!(resolution.target_spec(), "127.0.0.1:8080");
        }

        // Another session is blocked with `ClaimedByOther`.
        let mut env_b = build_agent_ownership_env(lock_dir.path(), Some("session-b"));
        env_b.context.override_target_specifier(&None);
        let mut resolver_b = MockTargetResolver::new();
        resolver_b.expect_discovered_targets().times(1).return_once(|_| {
            Ok(vec![TargetHandle {
                node_name: Some("node-a".to_string()),
                state: discovery::TargetState::Product {
                    addrs: vec!["127.0.0.1:8080".parse().unwrap()],
                    serial: Some("SER123".to_string()),
                },
                manual: false,
            }])
        });
        let err =
            Resolution::try_from_env_context_with_resolver(&resolver_b, &env_b.context, false)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("claimed by agent session 'session-a'"), "{err}");
    }

    #[fuchsia::test]
    async fn test_try_from_env_context_bypasses_cache_when_agent_ownership_active() {
        let lock_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let mut env = ffx_config::test_env()
            .runtime_config(keys::AGENT_TARGET_OWNERSHIP, true)
            .runtime_config(keys::AGENT_LOCK_DIR, lock_dir.path().to_str().unwrap())
            .runtime_config(keys::DISCOVERY_CACHE_DIR_CONFIG, cache_dir.path().to_str().unwrap())
            .env_var("ANTIGRAVITY_AGENT", "1")
            .env_var("ANTIGRAVITY_CONVERSATION_ID", "session-a")
            .build()
            .unwrap();
        let mut cached = TargetInfo::default();
        cached.nodename = Some("cached-node".to_string());
        cached.serial_number = Some("STALE-OLD".to_string());
        cached.addresses = vec!["127.0.0.1:8022".parse().unwrap()];
        cached.target_state = info::TargetState::Product;
        let cache_file = crate::cache::get_discovery_cache_file(&env.context).unwrap();
        crate::cache::Cache::new(vec![cached]).save(&cache_file).unwrap();

        // Even when the stale cached serial is claimed, an active agent bypasses the discovery
        // cache and checks ownership against the freshly discovered target.
        ffx_agent::claim_target(&env.context, "STALE-OLD", "session-a").unwrap();
        env.context.override_target_specifier(&Some("cached-node".to_string()));
        let mut live_resolver = MockTargetResolver::new();
        live_resolver.expect_try_resolve_manual_target().returning(|_, _| Ok(None));
        live_resolver.expect_discovered_targets().times(1).return_once(|_| {
            Ok(vec![TargetHandle {
                node_name: Some("cached-node".to_string()),
                state: discovery::TargetState::Product {
                    addrs: vec!["127.0.0.1:9022".parse().unwrap()],
                    serial: Some("LIVE-NEW".to_string()),
                },
                manual: false,
            }])
        });
        let err =
            Resolution::try_from_env_context_with_resolver(&live_resolver, &env.context, true)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("ffx agent claim id:LIVE-NEW"), "{err}");

        ffx_agent::claim_target(&env.context, "LIVE-NEW", "session-a").unwrap();
        let mut live_resolver_ok = MockTargetResolver::new();
        live_resolver_ok.expect_try_resolve_manual_target().returning(|_, _| Ok(None));
        live_resolver_ok.expect_discovered_targets().times(1).return_once(|_| {
            Ok(vec![TargetHandle {
                node_name: Some("cached-node".to_string()),
                state: discovery::TargetState::Product {
                    addrs: vec!["127.0.0.1:9022".parse().unwrap()],
                    serial: Some("LIVE-NEW".to_string()),
                },
                manual: false,
            }])
        });
        let resolution =
            Resolution::try_from_env_context_with_resolver(&live_resolver_ok, &env.context, true)
                .await
                .expect("claimed freshly discovered target should resolve");
        assert_eq!(resolution.target_spec(), "127.0.0.1:9022");

        // Non-agent (human) invocations still hit the discovery cache as usual.
        let mut human_env = ffx_config::test_env()
            .runtime_config(keys::AGENT_TARGET_OWNERSHIP, true)
            .runtime_config(keys::AGENT_LOCK_DIR, lock_dir.path().to_str().unwrap())
            .runtime_config(keys::DISCOVERY_CACHE_DIR_CONFIG, cache_dir.path().to_str().unwrap())
            .build()
            .unwrap();
        human_env.context.override_target_specifier(&Some("cached-node".to_string()));
        let mut uncalled_resolver = MockTargetResolver::new();
        uncalled_resolver.expect_discovered_targets().times(0);
        uncalled_resolver.expect_try_resolve_manual_target().times(0);
        let cached_res = Resolution::try_from_env_context_with_resolver(
            &uncalled_resolver,
            &human_env.context,
            true,
        )
        .await
        .expect("human caller should still resolve from discovery cache");
        assert_eq!(cached_res.target_spec(), "127.0.0.1:8022");
    }

    #[fuchsia::test]
    async fn test_discover_single_default_target_and_handle_ownership() {
        let lock_dir = tempfile::tempdir().unwrap();
        let mut env = build_agent_ownership_env(lock_dir.path(), Some("session-a"));

        env.context.override_target_specifier(&Some("127.0.0.1:8022".to_string()));
        let err = discover_single_default_target(&env.context).await.unwrap_err();
        assert!(
            matches!(
                err,
                crate::FfxTargetCrateError::AgentLock(
                    ffx_agent::AgentLockError::TargetSerialRequired { .. }
                )
            ),
            "{err:?}"
        );

        env.context.override_target_specifier(&Some("id:SER999".to_string()));
        let err = discover_single_default_target(&env.context).await.unwrap_err();
        assert!(
            matches!(
                err,
                crate::FfxTargetCrateError::AgentLock(ffx_agent::AgentLockError::NotClaimed(ref s))
                    if s == "SER999"
            ),
            "{err:?}"
        );

        let fastboot_handle = TargetHandle {
            node_name: Some("fb-node".to_string()),
            state: discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "FB123".to_string(),
                connection_state: discovery::FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        assert!(matches!(
            verify_handle_ownership(&env.context, &fastboot_handle, &TargetInfoQuery::First),
            Err(ffx_agent::AgentLockError::NotClaimed(ref s)) if s == "FB123"
        ));
        ffx_agent::claim_target(&env.context, "FB123", "session-a").unwrap();
        verify_handle_ownership(&env.context, &fastboot_handle, &TargetInfoQuery::First).unwrap();
    }
}
