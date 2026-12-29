// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
pub use crate::fidl_pipe::FidlPipe;
use crate::info::{self, TargetInfo};
use crate::resolve::{DEFAULT_NODENAME, non_default_serial};
pub use crate::resolve::{
    DefaultTargetResolver, Resolution, TargetResolver, get_discovery_stream, resolve_target_address,
};
use crate::{KnockCriticalError, KnockError, KnockNonCriticalError, TargetInfoQuery};

use addr::TargetAddr;
use anyhow::Result;
use ffx_config::EnvironmentContext;
use fuchsia_async::TimeoutExt;
use futures::StreamExt;
use safe_string::TermSafe;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const DEFAULT_SSH_TIMEOUT_MS: u64 = 10000;

#[derive(Debug)]
struct IdentifiedTargetInfo {
    rcs_state: info::RemoteControlState,
    nodename: Option<String>,
    product_config: Option<String>,
    board_config: Option<String>,
    boot_id: Option<u64>,
    serial_number: Option<String>,
}

impl IdentifiedTargetInfo {
    fn with_rcs_state(rcs_state: info::RemoteControlState) -> Self {
        Self {
            rcs_state,
            nodename: None,
            product_config: None,
            board_config: None,
            boot_id: None,
            serial_number: None,
        }
    }
}

async fn try_get_target_info(
    spec: TargetInfoQuery,
    context: &EnvironmentContext,
) -> Result<IdentifiedTargetInfo, KnockError> {
    // We want to make sure to provide an up-to-date list, so don't rely on the cache
    let resolution = resolve_target_address(&spec, false, context)
        .await
        .map_err(|e| KnockError::Critical(KnockCriticalError::TargetError(format!("{:?}", e))))?;
    match resolution.identify(context).await {
        Ok(id_result) => Ok(IdentifiedTargetInfo {
            rcs_state: info::RemoteControlState::Up,
            nodename: id_result.nodename,
            product_config: id_result.product_config,
            board_config: id_result.board_config,
            boot_id: id_result.boot_id,
            serial_number: id_result.serial_number,
        }),
        // Non-critical error allows get_target_info to fall back to subsequent addresses.
        Err(e) => Err(KnockError::NonCritical(KnockNonCriticalError::RcsKnockFailed {
            detail: format!("{:?}", e),
        })),
    }
}

async fn get_target_info(
    context: &EnvironmentContext,
    addrs: &[addr::TargetAddr],
) -> Result<IdentifiedTargetInfo> {
    let ssh_timeout: u64 =
        context.get("target.host_pipe_ssh_timeout").unwrap_or(DEFAULT_SSH_TIMEOUT_MS);
    let ssh_timeout = Duration::from_millis(ssh_timeout);
    for addr in addrs {
        let query = TargetInfoQuery::from(addr.clone());
        log::debug!("Trying to make a connection to query {query:?}");
        match try_get_target_info(query, context)
            .on_timeout(ssh_timeout, || {
                Err(KnockError::NonCritical(KnockNonCriticalError::Timeout {
                    detail: "knock_rcs() timed out".to_string(),
                }))
            })
            .await
        {
            Ok(res) => {
                return Ok(res);
            }
            Err(KnockError::NonCritical(e)) => {
                // If identification fails or times out on this transport, try the next
                // address in priority order (e.g. falling back from network to USB or UART).
                log::debug!("Could not connect to {addr:?}: {e:?}");
                continue;
            }
            e => {
                log::debug!("Got error {e:?} when trying to connect to {addr:?}");
                return Ok(IdentifiedTargetInfo::with_rcs_state(info::RemoteControlState::Unknown));
            }
        }
    }
    Ok(IdentifiedTargetInfo::with_rcs_state(info::RemoteControlState::Down))
}

fn apply_identified_info(info: &mut TargetInfo, identified: IdentifiedTargetInfo) {
    // Manual target handles carry their address string as a placeholder nodename;
    // prefer the nodename reported by RCS identification while preserving discovered
    // nodenames on non-manual handles (e.g., GCE advertised instance names).
    let identified_nodename =
        identified.nodename.filter(|n| !n.is_empty() && n != DEFAULT_NODENAME);
    if info.is_manual || info.nodename.as_deref().is_none_or(str::is_empty) {
        if let Some(nodename) = identified_nodename {
            info.nodename = Some(nodename);
        }
    }
    info.rcs_state = identified.rcs_state;
    info.board_config = identified.board_config;
    info.product_config = identified.product_config;
    info.boot_id = identified.boot_id;
    // Preserve the handle's existing serial_number (including Fastboot's `Some("")`, which
    // `ffx target list --machine json` renders as `""` rather than `"<unknown>"`) unless
    // RCS identification reports a real non-default serial.
    if let Some(serial) = non_default_serial(identified.serial_number.as_deref()) {
        info.serial_number = Some(serial.to_owned());
    }
}

// Convert the handle to a TargetInfo, filling in the information from the target if we are
// asked to make a connection to RCS.
async fn handle_to_info(
    context: &EnvironmentContext,
    handle: discovery::TargetHandle,
    connect_to_target: bool,
    query: TargetInfoQuery,
) -> Result<TargetInfo> {
    let identified = if let discovery::TargetState::Product { ref addrs, .. } = handle.state {
        // A let-chain would be cleaner, but they are only available in Rust 2024
        if connect_to_target {
            get_target_info(context, addrs).await?
        } else {
            IdentifiedTargetInfo::with_rcs_state(info::RemoteControlState::Unknown)
        }
    } else {
        IdentifiedTargetInfo::with_rcs_state(info::RemoteControlState::Unknown)
    };
    let mut info: TargetInfo = handle.into();
    apply_identified_info(&mut info, identified);
    info.is_default = Some(info.match_query(&query));
    Ok(info)
}

async fn handles_to_infos(
    stream: impl futures::Stream<Item = discovery::TargetHandle>,
    ctx: &EnvironmentContext,
    connect: bool,
) -> Result<Vec<TargetInfo>> {
    let default = TargetInfoQuery::try_from(crate::get_target_specifier(ctx)?)?;

    let infos: Vec<Result<TargetInfo>> = stream
        .map(|t| handle_to_info(ctx, t, connect, default.clone()))
        .buffered(16)
        .collect()
        .await;
    let targets = infos.into_iter().collect::<Result<Vec<_>>>()?;
    let targets = merge_target_addrs(targets);
    Ok(targets)
}

// Merge targets that have the same serial number or boot_id.
//
// We prefer merging by boot_id first, as it is more reliable (it only ever
// matches the same device boot instance, whereas serial numbers can be duplicate
// in misconfigured environments). If a target has a boot_id, we combine its
// addresses with any other targets sharing the same boot_id.
//
// If a target has no boot_id but has a serial number, we fall back to merging
// by serial number.
fn merge_target_addrs(targets: Vec<TargetInfo>) -> Vec<TargetInfo> {
    let mut boot_merged: HashMap<u64, TargetInfo> = HashMap::with_capacity(targets.len());
    let mut serial_merged: HashMap<String, TargetInfo> = HashMap::with_capacity(targets.len());
    let mut unmerged = HashSet::with_capacity(targets.len());

    for mut t in targets {
        // Sort addresses by transport connection priority (VSOCK -> USB -> Network, with
        // link-local IPv6 preferred -> UART) to ensure deterministic ordering and preferred
        // connection order.
        t.addresses.sort_by(TargetAddr::compare_by_priority);
        t.addresses.dedup();

        if let Some(boot_id) = t.boot_id {
            match boot_merged.entry(boot_id) {
                Entry::Occupied(mut e) => merge_infos(e.get_mut(), t),
                Entry::Vacant(e) => {
                    e.insert(t);
                }
            }
        } else if let Some(serial) = non_default_serial(t.serial_number.as_deref()) {
            match serial_merged.entry(serial.to_owned()) {
                Entry::Occupied(mut e) => merge_infos(e.get_mut(), t),
                Entry::Vacant(e) => {
                    e.insert(t);
                }
            }
        } else {
            unmerged.insert(t);
        }
    }

    let mut result = Vec::with_capacity(boot_merged.len() + serial_merged.len() + unmerged.len());
    result.extend(boot_merged.into_values());
    merge_serial_targets(&mut result, serial_merged.into_values());
    merge_unmerged_targets(&mut result, unmerged);
    result
}

fn merge_unmerged_targets(
    result: &mut Vec<TargetInfo>,
    unmerged_targets: impl IntoIterator<Item = TargetInfo>,
) {
    for t in unmerged_targets {
        if let Some(nodename) = t.nodename.as_ref().filter(|n| !n.is_empty()) {
            let mut matches = result
                .iter_mut()
                .filter(|x| {
                    x.nodename.as_ref() == Some(nodename)
                        && non_default_serial(x.serial_number.as_deref()).is_some()
                })
                .collect::<Vec<_>>();
            if matches.len() == 1 {
                merge_infos(matches[0], t);
                continue;
            }
        }
        result.push(t);
    }
}

fn merge_serial_targets(
    result: &mut Vec<TargetInfo>,
    serial_targets: impl IntoIterator<Item = TargetInfo>,
) {
    for t in serial_targets {
        if let Some(serial) = non_default_serial(t.serial_number.as_deref()) {
            let mut matches = result
                .iter_mut()
                .filter(|x| non_default_serial(x.serial_number.as_deref()) == Some(serial))
                .collect::<Vec<_>>();
            if matches.len() == 1 {
                merge_infos(matches[0], t);
                continue;
            } else if matches.len() > 1 {
                let boot_ids = matches.iter().map(|x| x.boot_id).collect::<Vec<_>>();
                log::warn!("{}", format_ambiguous_serial_warning(serial, &boot_ids));
            }
        }
        result.push(t);
    }
}

fn format_ambiguous_serial_warning(serial: &str, boot_ids: &[impl std::fmt::Debug]) -> String {
    format!(
        "Multiple targets discovered with the same serial number '{}' but different boot IDs ({boot_ids:?}). Ambiguous serial target will not be merged.",
        TermSafe::from_str_escaped(serial),
    )
}

fn merge_infos(a: &mut TargetInfo, b: TargetInfo) {
    a.addresses.extend(b.addresses);
    // Maintain transport priority order (VSOCK -> USB -> Network -> UART).
    a.addresses.sort_by(TargetAddr::compare_by_priority);
    a.addresses.dedup();

    let a_has_name = a.nodename.as_deref().is_some_and(|n| !n.is_empty());
    let b_has_name = b.nodename.as_deref().is_some_and(|n| !n.is_empty());
    if b_has_name && ((a.is_manual && !b.is_manual) || !a_has_name) {
        a.nodename = b.nodename;
    }
    a.is_manual &= b.is_manual;

    if non_default_serial(a.serial_number.as_deref()).is_none()
        && non_default_serial(b.serial_number.as_deref()).is_some()
    {
        a.serial_number = b.serial_number;
    } else {
        a.serial_number = a.serial_number.take().or(b.serial_number);
    }
    a.boot_id = a.boot_id.take().or(b.boot_id);
    a.product_config = a.product_config.take().or(b.product_config);
    a.board_config = a.board_config.take().or(b.board_config);

    if a.rcs_state == info::RemoteControlState::Unknown
        || a.rcs_state == info::RemoteControlState::Down
    {
        a.rcs_state = b.rcs_state;
    }
    if a.target_state == info::TargetState::Unknown {
        a.target_state = b.target_state;
    }

    a.is_default = match (a.is_default, b.is_default) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        (None, None) => None,
    };
}

pub async fn list_targets(
    ctx: &EnvironmentContext,
    query: TargetInfoQuery,
    include_usb: bool,
    include_mdns: bool,
    connect: bool,
) -> std::result::Result<Vec<TargetInfo>, crate::FfxTargetCrateError> {
    // When explicitly listing all targets, we don't want to use the
    // cache, for a couple reasons:
    // * explicitly listing the targets probably warrants accurate results
    // * if we get back a stale target, we don't want to waste time trying
    //   to connect to RCS
    let stream = get_discovery_stream(query, include_usb, include_mdns, ctx)?;
    Ok(handles_to_infos(stream, ctx, connect).await?)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::info::{RemoteControlState, TargetState};
    use addr::TargetAddr;
    use std::collections::HashSet;
    use std::net::TcpListener;

    #[fuchsia::test]
    async fn test_serial_addresses() {
        // USB targets should have an empty list of addresses
        let env = ffx_config::test_init().unwrap();
        let handle = discovery::TargetHandle {
            node_name: Some("nodename".to_string()),
            state: discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "12345678".to_string(),
                connection_state: discovery::FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let stream = futures::stream::once(async { handle });
        let targets = handles_to_infos(stream, &env.context, true).await;
        let targets = targets.unwrap();
        assert!(targets[0].addresses.is_empty());
    }

    #[fuchsia::test]
    async fn test_handle_to_info_address_sorting() {
        let env = ffx_config::test_init().unwrap();
        let non_link_local_addr: addr::TargetAddr = "[2001:db8::1]:0".parse().unwrap();
        let link_local_addr: addr::TargetAddr = "[fe80::1]:0".parse().unwrap();
        let handle = discovery::TargetHandle {
            node_name: Some("test-node".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![non_link_local_addr.clone(), link_local_addr.clone()],
                serial: None,
            },
            manual: false,
        };
        let info =
            handle_to_info(&env.context, handle, false, TargetInfoQuery::First).await.unwrap();
        let addrs = info.addresses;
        assert_eq!(addrs.len(), 2);
        let addrs: Vec<addr::TargetAddr> = addrs.into_iter().map(|a| a.into()).collect();
        // The link-local address should come first.
        assert_eq!(addrs[0], link_local_addr);
        assert_eq!(addrs[1], non_link_local_addr);
    }

    fn make_target_info(addr: &TargetAddr, boot_id: Option<u64>) -> TargetInfo {
        TargetInfo {
            nodename: Some("t".to_string()),
            addresses: vec![addr.clone()],
            rcs_state: RemoteControlState::Up,
            target_state: TargetState::Product,
            product_config: Some("product".to_string()),
            board_config: Some("board".to_string()),
            serial_number: None,
            is_manual: false,
            boot_id,
            is_default: None,
        }
    }

    #[fuchsia::test]
    fn test_merge_target_ip_addrs() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let t1 = make_target_info(&addr1, Some(999));
        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let t2 = make_target_info(&addr2, Some(999));
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 1);
        let merged = vec![addr1, addr2];
        let target0 = targets[0].clone();
        assert_eq!(
            HashSet::<TargetAddr>::from_iter(target0.addresses.into_iter()),
            HashSet::from_iter(merged.into_iter())
        );
    }

    #[fuchsia::test]
    fn test_merge_target_duplicate_addrs() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let t1 = make_target_info(&addr1, Some(999));
        let t2 = make_target_info(&addr1, Some(999));
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 1);
        let target0 = targets[0].clone();
        assert_eq!(target0.addresses.len(), 1);
        assert_eq!(target0.addresses[0], addr1);
    }

    #[fuchsia::test]
    fn test_merge_target_non_ip_addrs() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let t1 = make_target_info(&addr1, Some(999));
        let addr2: addr::TargetAddr = addr::TargetAddr::VSockCtx(123);
        let t2 = make_target_info(&addr2, Some(999));
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 1);
        let merged = vec![addr1, addr2];
        let target0 = targets[0].clone();
        assert_eq!(
            HashSet::<TargetAddr>::from_iter(target0.addresses.into_iter()),
            HashSet::from_iter(merged.into_iter())
        );
    }

    #[fuchsia::test]
    fn test_merge_target_distinct_bootids() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let t1 = make_target_info(&addr1, Some(888));
        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let t2 = make_target_info(&addr2, Some(999));
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 2);
    }

    #[fuchsia::test]
    fn test_merge_target_no_bootids() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let t1 = make_target_info(&addr1, None);
        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let t2 = make_target_info(&addr2, None);
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 2);
    }

    #[fuchsia::test]
    fn test_merge_target_one_bootid() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let t1 = make_target_info(&addr1, Some(999));
        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let t2 = make_target_info(&addr2, None);
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 2);
    }

    #[fuchsia::test]
    fn test_merge_target_duplicate_targets_no_bootid() {
        let addr1: addr::TargetAddr = "127.0.0.1:1".parse().unwrap();
        let t1 = make_target_info(&addr1, None);
        let t2 = make_target_info(&addr1, None);
        let t3 = make_target_info(&addr1, None);
        let targets = merge_target_addrs(vec![t1, t2, t3]);
        assert_eq!(targets.len(), 1);
    }

    #[fuchsia::test]
    fn test_merge_target_by_serial() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let mut t1 = make_target_info(&addr1, Some(999));
        t1.serial_number = Some("serial-123".to_string());

        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let mut t2 = make_target_info(&addr2, None);
        t2.serial_number = Some("serial-123".to_string());

        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 1);

        let target0 = &targets[0];
        assert_eq!(target0.serial_number.as_deref(), Some("serial-123"));
        assert_eq!(target0.boot_id, Some(999));
        assert_eq!(target0.addresses.len(), 2);
    }

    #[fuchsia::test]
    fn test_merge_target_is_default() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let mut t1 = make_target_info(&addr1, Some(999));
        t1.serial_number = Some("serial-123".to_string());
        t1.is_default = Some(true);

        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let mut t2 = make_target_info(&addr2, None);
        t2.serial_number = Some("serial-123".to_string());
        t2.is_default = None;

        let targets = merge_target_addrs(vec![t1.clone(), t2.clone()]);
        assert_eq!(targets[0].is_default, Some(true));

        t1.is_default = None;
        t2.is_default = Some(true);
        let targets = merge_target_addrs(vec![t1.clone(), t2.clone()]);
        assert_eq!(targets[0].is_default, Some(true));

        t1.is_default = Some(false);
        t2.is_default = None;
        let targets = merge_target_addrs(vec![t1.clone(), t2.clone()]);
        assert_eq!(targets[0].is_default, Some(false));

        t1.is_default = None;
        t2.is_default = None;
        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets[0].is_default, None);
    }

    #[fuchsia::test]
    fn test_merge_target_multiple_boots_same_serial() {
        let addr1: addr::TargetAddr = "[fe80::1]:1".parse().unwrap();
        let mut t1 = make_target_info(&addr1, Some(999));
        t1.serial_number = Some("serial-123".to_string());
        t1.nodename = Some("node-1".to_string());

        let addr2: addr::TargetAddr = "[fe80::1]:2".parse().unwrap();
        let mut t2 = make_target_info(&addr2, Some(888));
        t2.serial_number = Some("serial-123".to_string());
        t2.nodename = Some("node-2".to_string());

        let addr3: addr::TargetAddr = "[fe80::1]:3".parse().unwrap();
        let mut t3 = make_target_info(&addr3, None);
        t3.serial_number = Some("serial-123".to_string());
        t3.nodename = Some("node-3".to_string());

        let targets = merge_target_addrs(vec![t1, t2, t3]);
        assert_eq!(targets.len(), 3);

        let mut addr_lens: Vec<usize> = targets.iter().map(|x| x.addresses.len()).collect();
        addr_lens.sort();
        assert_eq!(addr_lens, vec![1, 1, 1]);
    }

    #[fuchsia::test]
    fn test_merge_target_usb_with_serial_and_mdns_without_serial_no_bootid() {
        let usb_addr = addr::TargetAddr::UsbCtx(3);
        let mut t_usb = make_target_info(&usb_addr, None);
        t_usb.serial_number = Some("55291FDCH00AYZ".to_string());
        t_usb.nodename = Some("fuchsia-ba3c-7a84-47a0".to_string());
        t_usb.rcs_state = RemoteControlState::Unknown;

        let mdns_addr: addr::TargetAddr = "[fe80::5417:7b2c:c9fc:a058%2]:0".parse().unwrap();
        let mut t_mdns = make_target_info(&mdns_addr, None);
        t_mdns.serial_number = None;
        t_mdns.nodename = Some("fuchsia-ba3c-7a84-47a0".to_string());
        t_mdns.rcs_state = RemoteControlState::Unknown;

        let targets = merge_target_addrs(vec![t_mdns, t_usb]);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].nodename.as_deref(), Some("fuchsia-ba3c-7a84-47a0"));
        assert_eq!(targets[0].serial_number.as_deref(), Some("55291FDCH00AYZ"));
        assert_eq!(targets[0].addresses, vec![usb_addr, mdns_addr]);
    }

    #[fuchsia::test]
    async fn test_handle_to_info_is_default() {
        let env = ffx_config::test_init().unwrap();
        let matching_nodename = "matching-node".to_string();
        let non_matching_nodename = "non-matching-node".to_string();
        let query = TargetInfoQuery::try_from(matching_nodename.clone()).unwrap();

        // Test with a matching target
        let matching_handle = discovery::TargetHandle {
            node_name: Some(matching_nodename.clone()),
            state: discovery::TargetState::Product { addrs: vec![], serial: None },
            manual: false,
        };
        let info =
            handle_to_info(&env.context, matching_handle, false, query.clone()).await.unwrap();
        assert_eq!(info.is_default, Some(true));

        // Test with a non-matching target
        let non_matching_handle = discovery::TargetHandle {
            node_name: Some(non_matching_nodename.clone()),
            state: discovery::TargetState::Product { addrs: vec![], serial: None },
            manual: false,
        };
        let info =
            handle_to_info(&env.context, non_matching_handle, false, query.clone()).await.unwrap();
        assert_eq!(info.is_default, Some(false));
    }

    #[fuchsia::test]
    async fn test_handle_to_info_serial_number() {
        let env = ffx_config::test_init().unwrap();
        let handle = discovery::TargetHandle {
            node_name: Some("test-node".to_string()),
            state: discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "fastboot_serial".to_string(),
                connection_state: discovery::FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let query = TargetInfoQuery::First;
        let info = handle_to_info(&env.context, handle, false, query).await.unwrap();
        assert_eq!(info.serial_number, Some("fastboot_serial".to_string()));
    }

    #[fuchsia::test]
    async fn test_handles_to_infos_concurrency() {
        let env = ffx_config::test_init().unwrap();
        let mut config = ffx_config::Config::from_env(&env.load()).unwrap();
        config
            .set(
                "target.host_pipe_ssh_timeout",
                ffx_config::ConfigLevel::User,
                serde_json::json!(50),
            )
            .unwrap();

        // Bind a local listener so the connection is accepted and hangs briefly (no Network Unreachable)
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle1 = discovery::TargetHandle {
            node_name: Some("target1-hang".to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![addr::TargetAddr::Net(addr)],
                serial: None,
            },
            manual: false,
        };

        let handle2 = discovery::TargetHandle {
            node_name: Some("target2-fast".to_string()),
            state: discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "2222".to_string(),
                connection_state: discovery::FastbootConnectionState::Usb,
            }),
            manual: false,
        };

        let stream_items = vec![handle1, handle2];
        let stream = futures::stream::iter(stream_items.into_iter());

        let targets = handles_to_infos(stream, &env.context, true).await.unwrap();

        assert_eq!(targets.len(), 2, "Expected 2 targets");
    }

    #[fuchsia::test]
    fn test_apply_identified_info_replaces_manual_placeholder_and_filters_defaults() {
        let addr: addr::TargetAddr = "192.168.1.10:22".parse().unwrap();
        let mut manual = make_target_info(&addr, None);
        manual.nodename = Some("192.168.1.10:22".to_string());
        manual.is_manual = true;

        apply_identified_info(
            &mut manual,
            IdentifiedTargetInfo {
                rcs_state: RemoteControlState::Up,
                nodename: Some("fuchsia-real".to_string()),
                product_config: None,
                board_config: None,
                boot_id: Some(42),
                serial_number: Some("fuchsia-default-serial-number".to_string()),
            },
        );
        assert_eq!(manual.nodename.as_deref(), Some("fuchsia-real"));
        assert_eq!(manual.serial_number, None);

        let mut discovered = make_target_info(&addr, None);
        discovered.nodename = Some("gce-instance".to_string());
        discovered.is_manual = false;
        apply_identified_info(
            &mut discovered,
            IdentifiedTargetInfo {
                rcs_state: RemoteControlState::Up,
                nodename: Some("fuchsia-mac-name".to_string()),
                product_config: None,
                board_config: None,
                boot_id: Some(43),
                serial_number: Some("SER-1".to_string()),
            },
        );
        assert_eq!(discovered.nodename.as_deref(), Some("gce-instance"));
        assert_eq!(discovered.serial_number.as_deref(), Some("SER-1"));
    }

    #[fuchsia::test]
    async fn test_handle_to_info_preserves_empty_fastboot_serial() {
        let env = ffx_config::test_init().unwrap();
        let addr: addr::TargetIpAddr = "[fe80::1]:5554".parse().unwrap();
        let handle = discovery::TargetHandle {
            node_name: Some("fuchsia-5254-1234-1234".to_string()),
            state: discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: String::new(),
                connection_state: discovery::FastbootConnectionState::Tcp(vec![addr]),
            }),
            manual: false,
        };
        let info =
            handle_to_info(&env.context, handle, true, TargetInfoQuery::First).await.unwrap();
        assert_eq!(info.serial_number, Some(String::new()));
    }

    #[fuchsia::test]
    fn test_merge_target_prefers_discovered_over_manual_regardless_of_order() {
        let manual_addr: addr::TargetAddr = "192.168.1.10:22".parse().unwrap();
        let mut manual = make_target_info(&manual_addr, Some(777));
        manual.nodename = Some("192.168.1.10:22".to_string());
        manual.is_manual = true;

        let mdns_addr: addr::TargetAddr = "[fe80::1]:22".parse().unwrap();
        let mut discovered = make_target_info(&mdns_addr, Some(777));
        discovered.nodename = Some("fuchsia-1234".to_string());
        discovered.is_manual = false;

        for pair in [vec![manual.clone(), discovered.clone()], vec![discovered, manual]] {
            let targets = merge_target_addrs(pair);
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].nodename.as_deref(), Some("fuchsia-1234"));
            assert!(!targets[0].is_manual);
        }
    }

    #[fuchsia::test]
    fn test_merge_target_does_not_merge_default_serial_number() {
        let addr1: addr::TargetAddr = "127.0.0.1:8022".parse().unwrap();
        let mut t1 = make_target_info(&addr1, None);
        t1.serial_number = Some("fuchsia-default-serial-number".to_string());

        let addr2: addr::TargetAddr = "127.0.0.1:8023".parse().unwrap();
        let mut t2 = make_target_info(&addr2, None);
        t2.serial_number = Some("fuchsia-default-serial-number".to_string());

        let targets = merge_target_addrs(vec![t1, t2]);
        assert_eq!(targets.len(), 2);
    }

    #[fuchsia::test]
    fn test_format_ambiguous_serial_warning_escapes_and_quotes_serial() {
        let msg = format_ambiguous_serial_warning(
            "ser\x1b[31m\nfake\u{009b}H",
            &[Some(1u64), Some(2u64)],
        );
        assert_eq!(
            msg,
            "Multiple targets discovered with the same serial number 'ser\\u{1b}[31m\\nfake\\u{9b}H' but different boot IDs ([Some(1), Some(2)]). Ambiguous serial target will not be merged."
        );
    }
}
