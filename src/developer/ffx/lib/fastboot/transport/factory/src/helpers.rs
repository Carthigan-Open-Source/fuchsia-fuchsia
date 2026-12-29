// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use discovery::{
    DiscoveryBuilder, DiscoverySources, FastbootConnectionState, TargetHandle, TargetState,
    TargetStateFilter,
};
use fastboot::command::{ClientVariable, Command};
use fastboot::reply::Reply;
use fastboot::{FastbootContext, send};
use ffx_config::EnvironmentContext;
use ffx_fastboot_interface::interface_factory::InterfaceFactoryError;
use fuchsia_async::{TimeoutExt, Timer};
use futures::io::{AsyncRead, AsyncWrite};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

const LIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Verifies that a newly opened network fastboot interface can actually communicate
/// with the target bootloader over the Fastboot protocol (and is not merely connected
/// to a local proxy whose remote USB target is mid-reboot).
pub(crate) async fn verify_fastboot_live<T: AsyncRead + AsyncWrite + Unpin>(
    interface: &mut T,
    addr: &SocketAddr,
) -> bool {
    match send(FastbootContext::new(), Command::GetVar(ClientVariable::Version), interface)
        .on_timeout(LIVE_CHECK_TIMEOUT, || {
            Err(fastboot::FastbootError::Read(fastboot::ReadError::Timeout))
        })
        .await
    {
        Ok(Reply::Okay(version)) => {
            log::debug!("Fastboot target {addr} is live (version: {version})");
            true
        }
        Ok(Reply::Fail(message)) => {
            log::warn!(
                "Failed to get variable \"version\" from {addr} with message: \"{message}\", \
                 but communicated over Fastboot protocol... continuing"
            );
            true
        }
        Err(e) => {
            log::debug!(
                "Fastboot target {addr}: could not communicate over Fastboot protocol: {e:#?}"
            );
            false
        }
        other => {
            log::debug!(
                "Fastboot target {addr}: got unexpected response getting variable: {other:#?}"
            );
            false
        }
    }
}

/// Converts the target identifier stored on a TCP/UDP Fastboot factory into a
/// [`discovery::query::TargetInfoQuery`] for mid-flash rediscovery.
pub(crate) fn query_for_target_name(target_name: &str) -> discovery::query::TargetInfoQuery {
    use discovery::query::TargetInfoQuery;
    match TargetInfoQuery::try_from(target_name) {
        Ok(TargetInfoQuery::Id(s)) if !s.is_empty() => TargetInfoQuery::Id(s),
        Ok(TargetInfoQuery::Nodename(s)) if !s.is_empty() => TargetInfoQuery::Nodename(s),
        Ok(TargetInfoQuery::NodenameOrId(s)) if !s.is_empty() => TargetInfoQuery::NodenameOrId(s),
        _ => TargetInfoQuery::First,
    }
}

/// Returns true if `target_name` identifies a specific target (nodename or serial ID) rather
/// than falling back to `TargetInfoQuery::First`.
pub fn has_specific_target_query(target_name: &str) -> bool {
    !matches!(query_for_target_name(target_name), discovery::query::TargetInfoQuery::First)
}

pub(crate) async fn rediscover_helper<F, U>(
    context: &EnvironmentContext,
    fastboot_file_path: &Option<PathBuf>,
    target_name: &String,
    mut filter: F,
    cb: &mut U,
) -> Result<(), InterfaceFactoryError>
where
    F: FnMut(&TargetHandle) -> bool,
    U: FnMut(FastbootConnectionState) -> Result<(), InterfaceFactoryError>,
{
    let query = query_for_target_name(target_name);
    if matches!(query, discovery::query::TargetInfoQuery::First) {
        // Without a nodename or serial ID, wildcard discovery can match another fastboot target
        // (or a stale devices-file entry) and replace the caller's target address. Keep the
        // existing address instead.
        log::debug!(
            "Skipping fastboot rediscovery for {target_name:?}: no specific nodename or serial ID"
        );
        return Ok(());
    }
    let discovery = DiscoveryBuilder::default()
        .set_source(
            DiscoverySources::MDNS | DiscoverySources::MANUAL | DiscoverySources::FASTBOOT_FILE,
        )
        .with_fastboot_devices_file_path(fastboot_file_path.clone())
        .with_state_filter(TargetStateFilter::FASTBOOT)
        .with_short_circuit_on_first(true)
        .build(context);
    let targets = discovery.discover_devices(query).await.map_err(anyhow::Error::from)?;
    for handle in targets {
        if filter(&handle) {
            // This is the first event that matches our name.
            // Mutate our internal understanding of the address
            // the target is at with the new address discovered
            match handle.state {
                TargetState::Fastboot(ts) => cb(ts.connection_state)?,
                state @ _ => {
                    return Err(InterfaceFactoryError::RediscoverTargetNotInFastboot(
                        target_name.to_string(),
                        state.to_string(),
                    ));
                }
            };
            return Ok(());
        }
    }
    Ok(())
}

/// Waits `wait_duration` and optionally runs `rediscover` if another open attempt remains
/// (`next_try <= max` or `open_retries` is `None`).
///
/// Skipping rediscovery after the final attempt avoids extra delay and preserves the failed
/// address reported in `InterfaceFactoryError::ConnectionError`. Callers pass
/// `should_rediscover = false` when `target_name` lacks a stable nodename or serial ID so
/// discovery cannot redirect to an unrelated fastboot target.
pub async fn wait_and_rediscover<F, Fut>(
    next_try: u64,
    open_retries: Option<u64>,
    wait_duration: Duration,
    should_rediscover: bool,
    rediscover: F,
) where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), InterfaceFactoryError>>,
{
    if open_retries.is_none_or(|max| next_try <= max) {
        Timer::new(wait_duration).await;
        if should_rediscover {
            // A remote fastboot proxy can close and rebind to a new ephemeral port after a reboot.
            let _ = rediscover().await;
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use discovery::query::TargetInfoQuery;

    #[fuchsia::test]
    fn test_query_for_target_name_empty_or_socket_addr_returns_first() {
        assert!(matches!(query_for_target_name(""), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("id:"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("serial:"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("name:"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("127.0.0.1"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("127.0.0.1:53027"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("[::1]:5554"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("usb:cid:42"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("vsock:cid:3"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("uart:/dev/ttyUSB0"), TargetInfoQuery::First));
        assert!(matches!(query_for_target_name("uart:"), TargetInfoQuery::First));
    }

    #[fuchsia::test]
    fn test_query_for_target_name_prefix_returns_id() {
        assert_eq!(query_for_target_name("id:serial123"), TargetInfoQuery::Id("serial123".into()));
        assert_eq!(
            query_for_target_name("serial:serial456"),
            TargetInfoQuery::Id("serial456".into())
        );
    }

    #[fuchsia::test]
    fn test_query_for_target_name_prefix_returns_nodename() {
        assert_eq!(
            query_for_target_name("name:fuchsia-5254-0063-5e7a"),
            TargetInfoQuery::Nodename("fuchsia-5254-0063-5e7a".into())
        );
    }

    #[fuchsia::test]
    fn test_query_for_target_name_nodename_returns_nodename_or_id() {
        match query_for_target_name("fuchsia-5254-0063-5e7a") {
            TargetInfoQuery::NodenameOrId(name) => assert_eq!(name, "fuchsia-5254-0063-5e7a"),
            other => panic!("Expected NodenameOrId, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn test_has_specific_target_query() {
        assert!(!has_specific_target_query(""));
        assert!(!has_specific_target_query("id:"));
        assert!(!has_specific_target_query("serial:"));
        assert!(!has_specific_target_query("name:"));
        assert!(!has_specific_target_query("127.0.0.1:53027"));
        assert!(!has_specific_target_query("[::1]:5554"));
        assert!(has_specific_target_query("id:serial123"));
        assert!(has_specific_target_query("serial:serial456"));
        assert!(has_specific_target_query("name:fuchsia-5254-0063-5e7a"));
        assert!(has_specific_target_query("fuchsia-5254-0063-5e7a"));
    }

    #[fuchsia::test]
    async fn test_wait_and_rediscover_runs_when_retries_remain() {
        let mut calls = 0;
        wait_and_rediscover(2, Some(2), Duration::ZERO, true, || {
            calls += 1;
            async { Ok(()) }
        })
        .await;
        assert_eq!(calls, 1);

        wait_and_rediscover(99, None, Duration::ZERO, true, || {
            calls += 1;
            async { Ok(()) }
        })
        .await;
        assert_eq!(calls, 2);

        wait_and_rediscover(2, Some(2), Duration::ZERO, false, || {
            calls += 1;
            async { Ok(()) }
        })
        .await;
        assert_eq!(calls, 2);
    }

    #[fuchsia::test]
    async fn test_wait_and_rediscover_skips_after_last_attempt() {
        let mut calls = 0;
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_and_rediscover(2, Some(1), Duration::from_secs(60), true, || {
                calls += 1;
                async { Ok(()) }
            }),
        )
        .await
        .expect("must not sleep after the last allowed attempt");
        assert_eq!(calls, 0);
    }
}
