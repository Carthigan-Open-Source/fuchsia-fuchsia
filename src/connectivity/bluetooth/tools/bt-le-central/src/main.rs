// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context as _, Error, format_err};
use argh::FromArgs;
use bt_gatt::Central;
use bt_gatt::central::{Filter, ScanFilter};
use bt_gatt_fuchsia::FuchsiaTypes;
use fidl_fuchsia_bluetooth_le::CentralMarker;
use fidl_fuchsia_bluetooth_sys::{AccessMarker, AccessProxy, Peer, TechnologyType};
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_bluetooth::assigned_numbers;
use fuchsia_bluetooth::types::{PeerId, Uuid};
use futures::FutureExt as _;
use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU64;
use std::str::FromStr;

use crate::central::{CentralState, CentralStatePtr};
use crate::gatt::repl::WatchDisconnect;

mod central;
mod gatt;

/// Act as a Bluetooth LE central to scan for and connect to peripherals.
#[derive(Debug, FromArgs, PartialEq)]
struct Args {
    #[argh(subcommand)]
    command: Command,
}

#[derive(Debug, FromArgs, PartialEq)]
#[argh(subcommand)]
enum Command {
    Scan(ScanArgs),
    Connect(ConnectArgs),
}

/// Scan for nearby devices and optionally connect to them.
#[derive(Debug, FromArgs, PartialEq)]
#[argh(subcommand, name = "scan")]
struct ScanArgs {
    /// number of scan results to return before scanning is stopped
    #[argh(option, short = 's')]
    scan_count: Option<NonZeroU64>,

    /// connect to the first connectable scan result
    #[argh(switch, short = 'c')]
    connect: bool,

    /// filter by device name
    #[argh(option, short = 'n')]
    name_filter: Option<String>,

    /// filter by service UUID or assigned name
    #[argh(option, short = 'u', from_str_fn(parse_service_uuid))]
    uuid_filter: Option<fidl_fuchsia_bluetooth::Uuid>,
}

impl ScanArgs {
    fn validate(&self) -> Result<(), Error> {
        if self.scan_count.is_some() && self.connect {
            return Err(format_err!("Cannot use both -s and -c options at the same time"));
        }
        Ok(())
    }
}

/// Connect to a peer using its ID or unique hex prefix.
#[derive(Debug, FromArgs, PartialEq)]
#[argh(subcommand, name = "connect")]
struct ConnectArgs {
    /// only discover services that match UUID
    #[argh(option, short = 'u')]
    uuid: Option<bt_common::Uuid>,

    /// peer ID or unique hex prefix
    #[argh(positional)]
    peer_id: String,
}

fn parse_service_uuid(val: &str) -> Result<fidl_fuchsia_bluetooth::Uuid, String> {
    // Try to find the UUID as an assigned number (name, abbreviation, number), and fall back to
    // constructing a Uuid from a full UUID string.
    assigned_numbers::find_service_uuid(val)
        .map(|sn| Uuid::new16(sn.number))
        .or_else(|| Uuid::from_str(val).ok())
        .map(Into::into)
        .ok_or_else(|| format!("invalid service UUID: {val}"))
}

async fn do_scan<T: bt_gatt::GattTypes>(
    args: ScanArgs,
    state: CentralStatePtr<T>,
) -> Result<(), Error>
where
    <T as bt_gatt::GattTypes>::Client: Clone + WatchDisconnect,
{
    args.validate()?;

    {
        let mut lock = state.lock();
        lock.remaining_scan_results = args.scan_count.map(NonZeroU64::get);
        lock.connect = args.connect;
    }

    let mut filters = ScanFilter::default();
    if let Some(uuid) = args.uuid_filter {
        let uuid = bt_gatt_fuchsia::to_gatt_uuid(&uuid);
        println!("Adding {} to the scan filter..", uuid.recognize());
        let _ = filters.add(Filter::ServiceUuid(uuid));
    }
    if let Some(name) = args.name_filter {
        println!("Filtering by names matching {}", name);
        let _ = filters.add(Filter::MatchesName(name));
    }
    let scan_fut = state.lock().get_central().scan(&[filters]);

    let watch_fut = central::watch_scan_results(state, scan_fut);

    watch_fut.await.map(|_| ())
}

// Matches bt-gap's PeerWatcher::MAX_PEERS_PER_WATCH so full pages trigger follow-up reads.
const WATCH_PEERS_PAGE_SIZE: usize = 64;
// Avoid hanging indefinitely when the peer cache holds an exact multiple of 64 entries.
const WATCH_PEERS_DRAIN_TIMEOUT: fasync::MonotonicDuration =
    fasync::MonotonicDuration::from_millis(100);
// Upper bound against a continuously churning peer cache.
const MAX_WATCH_PEERS_PAGES: usize = 1024;
// A PeerId wraps a u64 formatted as 16 lowercase hex characters.
const PEER_ID_HEX_LEN: usize = 16;

fn normalize_peer_id_prefix(input: &str) -> Result<String, Error> {
    let hex = input.strip_prefix("0x").or_else(|| input.strip_prefix("0X")).unwrap_or(input);
    if hex.is_empty() || hex.len() > PEER_ID_HEX_LEN || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(format_err!("invalid peer id"));
    }
    Ok(hex.to_ascii_lowercase())
}

fn match_peer_id_prefix(prefix: &str, peers: &HashMap<PeerId, Peer>) -> Result<PeerId, Error> {
    let mut matches = BTreeSet::new();
    for (&id, peer) in peers {
        if peer.technology == Some(TechnologyType::Classic) {
            continue;
        }
        if id.to_string().starts_with(prefix) {
            let _ = matches.insert(id.0);
        }
    }

    let mut iter = matches.iter().copied();
    match (iter.next(), iter.next()) {
        (None, _) => Err(format_err!("no known LE peer matches id prefix \"{prefix}\"")),
        (Some(id), None) => Ok(PeerId(id)),
        (Some(_), Some(_)) => {
            let ids =
                matches.into_iter().map(|id| PeerId(id).to_string()).collect::<Vec<_>>().join(", ");
            Err(format_err!("ambiguous peer id prefix \"{prefix}\" matches: {ids}"))
        }
    }
}

async fn resolve_peer_id<F>(input: &str, connect_access: F) -> Result<PeerId, Error>
where
    F: FnOnce() -> Result<AccessProxy, Error>,
{
    let normalized = normalize_peer_id_prefix(input)?;
    if normalized.len() == PEER_ID_HEX_LEN {
        return PeerId::from_str(&normalized);
    }

    let access = connect_access()?;
    let mut peers = HashMap::new();
    for page in 0..MAX_WATCH_PEERS_PAGES {
        let next_page = if page == 0 {
            Some(access.watch_peers().await)
        } else {
            access.watch_peers().map(Some).on_timeout(WATCH_PEERS_DRAIN_TIMEOUT, || None).await
        };
        let Some(result) = next_page else {
            break;
        };
        let (updated, removed) =
            result.context("Failed to query known peers from Access service")?;
        let page_len = updated.len();
        for peer in updated {
            if let Some(fidl_id) = peer.id {
                let _ = peers.insert(PeerId::from(fidl_id), peer);
            }
        }
        for fidl_id in removed {
            let _ = peers.remove(&PeerId::from(fidl_id));
        }
        if page_len < WATCH_PEERS_PAGE_SIZE {
            break;
        }
    }

    match_peer_id_prefix(&normalized, &peers)
}

async fn do_connect<T: bt_gatt::GattTypes>(
    state: CentralStatePtr<T>,
    args: ConnectArgs,
) -> Result<(), Error>
where
    <T as bt_gatt::GattTypes>::Client: Clone + WatchDisconnect,
{
    let peer_id = resolve_peer_id(&args.peer_id, || {
        fuchsia_component::client::connect_to_protocol::<AccessMarker>()
            .context("Failed to connect to Bluetooth Access service")
    })
    .await?;

    let central = state.lock().get_central();
    central::connect::<T>(central, bt_gatt_fuchsia::to_gatt_peer_id(&peer_id.into()), args.uuid)
        .await
}

fn main() -> Result<(), Error> {
    let args: Args = argh::from_env();

    let mut executor = fasync::LocalExecutorBuilder::new().build();
    let central_svc = fuchsia_component::client::connect_to_protocol::<CentralMarker>()
        .context("Failed to connect to BLE Central service")?;

    let central = bt_gatt_fuchsia::Central::new(central_svc);

    let state = CentralState::<FuchsiaTypes>::new(central);

    let fut = async {
        match args.command {
            Command::Scan(scan_args) => do_scan(scan_args, state.clone()).await,
            Command::Connect(connect_args) => do_connect(state.clone(), connect_args).await,
        }
    };

    executor.run_singlethreaded(fut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_bluetooth_sys::AccessRequest;
    use futures::StreamExt as _;
    use std::task::Poll;

    fn peer(id: u64, technology: Option<TechnologyType>) -> Peer {
        Peer {
            id: Some(fidl_fuchsia_bluetooth::PeerId { value: id }),
            technology,
            ..Default::default()
        }
    }

    async fn resolve_with_pages(
        input: &str,
        pages: Vec<(Vec<Peer>, Vec<u64>)>,
    ) -> Result<PeerId, Error> {
        let (proxy, mut stream) = create_proxy_and_stream::<AccessMarker>();
        let server_fut = async move {
            for (updated, removed) in pages {
                let Some(Ok(AccessRequest::WatchPeers { responder })) = stream.next().await else {
                    panic!("expected WatchPeers request");
                };
                let removed_ids: Vec<_> = removed
                    .into_iter()
                    .map(|value| fidl_fuchsia_bluetooth::PeerId { value })
                    .collect();
                responder.send(&updated, &removed_ids).expect("send watch_peers response");
            }
        };
        let client_fut = resolve_peer_id(input, move || Ok(proxy));
        let (result, ()) = futures::join!(client_fut, server_fut);
        result
    }

    async fn resolve_with_peers(input: &str, peers: Vec<Peer>) -> Result<PeerId, Error> {
        resolve_with_pages(input, vec![(peers, vec![])]).await
    }

    #[fuchsia::test]
    fn parse_scan_args() {
        let args = Args::from_args(&["bt-le-central"], &["scan"]).expect("bare scan should parse");
        assert_eq!(
            args,
            Args {
                command: Command::Scan(ScanArgs {
                    scan_count: None,
                    connect: false,
                    name_filter: None,
                    uuid_filter: None,
                }),
            }
        );

        let args = Args::from_args(
            &["bt-le-central"],
            &["scan", "-s", "5", "-n", "my-device", "-u", "180d"],
        )
        .expect("short scan options should parse");
        let Command::Scan(scan) = args.command else {
            panic!("expected scan subcommand");
        };
        assert_eq!(scan.scan_count, NonZeroU64::new(5));
        assert!(!scan.connect);
        assert_eq!(scan.name_filter.as_deref(), Some("my-device"));
        assert_eq!(scan.uuid_filter, Some(Uuid::new16(0x180d).into()));
        assert!(scan.validate().is_ok());

        let custom_uuid = "9ec813b4-256b-4090-93a8-a4f0e9107733";
        assert!(assigned_numbers::find_service_uuid(custom_uuid).is_none());
        let args = Args::from_args(
            &["bt-le-central"],
            &["scan", "--connect", "--name-filter", "other", "--uuid-filter", custom_uuid],
        )
        .expect("long scan options should parse");
        let Command::Scan(scan) = args.command else {
            panic!("expected scan subcommand");
        };
        assert_eq!(scan.scan_count, None);
        assert!(scan.connect);
        assert_eq!(scan.name_filter.as_deref(), Some("other"));
        assert_eq!(
            scan.uuid_filter,
            Some(Uuid::from_str(custom_uuid).expect("valid 128-bit UUID").into())
        );
        assert!(scan.validate().is_ok());

        let assigned = Args::from_args(&["bt-le-central"], &["scan", "-u", "HRS"])
            .expect("assigned service abbreviation should parse");
        let Command::Scan(scan) = assigned.command else {
            panic!("expected scan subcommand");
        };
        assert_eq!(scan.uuid_filter, Some(Uuid::new16(0x180d).into()));
    }

    #[fuchsia::test]
    fn parse_scan_conflict_and_errors() {
        let args = Args::from_args(&["bt-le-central"], &["scan", "-s", "3", "-c"])
            .expect("conflicting scan flags parse before validation");
        let Command::Scan(scan) = args.command else {
            panic!("expected scan subcommand");
        };
        let err = scan.validate().expect_err("-s and -c together should fail validation");
        assert!(err.to_string().contains("Cannot use both -s and -c"), "{err}");

        for invalid in [
            &["scan", "-s", "0"][..],
            &["scan", "-s", "-1"],
            &["scan", "-s", "abc"],
            &["scan", "-u", "not-a-uuid"],
            &["scan", "--scan-count=5"],
            &["scan", "-n", "a", "-n", "b"],
            &["scan", "-s", "1", "-s", "2"],
        ] {
            let Err(err) = Args::from_args(&["bt-le-central"], invalid) else {
                panic!("expected parse failure for {invalid:?}");
            };
            assert_eq!(err.status, Err(()), "expected error exit status for {invalid:?}");
        }
    }

    #[fuchsia::test]
    fn parse_connect_args_and_errors() {
        let args = Args::from_args(&["bt-le-central"], &["connect", "0123456789abcdef"])
            .expect("connect with peer id should parse");
        assert_eq!(
            args,
            Args {
                command: Command::Connect(ConnectArgs {
                    uuid: None,
                    peer_id: "0123456789abcdef".to_string(),
                }),
            }
        );

        let expected_uuid: bt_common::Uuid = "180d".parse().expect("valid 16-bit UUID");
        for argv in [
            &["connect", "abcd", "-u", "180d"][..],
            &["connect", "-u", "180d", "abcd"],
            &["connect", "--uuid", "0000180d-0000-1000-8000-00805f9b34fb", "abcd"],
        ] {
            let args = Args::from_args(&["bt-le-central"], argv)
                .unwrap_or_else(|e| panic!("connect args {argv:?} should parse: {e:?}"));
            assert_eq!(
                args,
                Args {
                    command: Command::Connect(ConnectArgs {
                        uuid: Some(expected_uuid),
                        peer_id: "abcd".to_string(),
                    }),
                }
            );
        }

        for invalid in [
            &["connect"][..],
            &["connect", "abcd", "-u", "not-a-uuid"],
            &["connect", "abcd", "-u", "180d", "-u", "180f"],
            &["connect", "--uuid=180d", "abcd"],
        ] {
            let Err(err) = Args::from_args(&["bt-le-central"], invalid) else {
                panic!("expected parse failure for {invalid:?}");
            };
            assert_eq!(err.status, Err(()), "expected error exit status for {invalid:?}");
        }
    }

    #[fuchsia::test]
    fn parse_top_level_help_and_errors() {
        for help_argv in [&["--help"][..], &["scan", "--help"], &["connect", "--help"]] {
            let Err(exit) = Args::from_args(&["bt-le-central"], help_argv) else {
                panic!("{help_argv:?} should return EarlyExit");
            };
            assert_eq!(exit.status, Ok(()), "expected zero exit status for {help_argv:?}");
        }

        for invalid in [&[][..], &["unknown"]] {
            let Err(err) = Args::from_args(&["bt-le-central"], invalid) else {
                panic!("expected parse failure for {invalid:?}");
            };
            assert_eq!(err.status, Err(()), "expected error exit status for {invalid:?}");
        }
    }

    #[fuchsia::test]
    async fn resolve_full_peer_id_skips_access() {
        let expected = PeerId(0x0123_4567_89ab_cdef);
        for input in
            ["0123456789abcdef", "0123456789ABCDEF", "0x0123456789abcdef", "0X0123456789ABCDEF"]
        {
            let resolved = resolve_peer_id(input, || {
                panic!("connect_access should not be called for {input}")
            })
            .await
            .expect("full peer id should resolve");
            assert_eq!(resolved, expected, "input: {input}");
        }
    }

    #[fuchsia::test]
    async fn resolve_invalid_peer_id_skips_access() {
        for input in
            ["", "0x", "0X", "not-hex", "123g", "0123456789abcdef0", "0x0123456789abcdef0", "+1234"]
        {
            let err = resolve_peer_id(input, || {
                panic!("connect_access should not be called for {input}")
            })
            .await
            .expect_err("invalid peer id should fail");
            assert!(
                err.to_string().contains("invalid peer id"),
                "unexpected error for {input:?}: {err}"
            );
        }
    }

    #[fuchsia::test]
    async fn resolve_unique_partial_prefix() {
        let peers = vec![
            peer(0x00ab_cdef_1234_5678, Some(TechnologyType::LowEnergy)),
            peer(0x1111_2222_3333_4444, Some(TechnologyType::LowEnergy)),
        ];

        for input in ["00ab", "00AB", "0x00ab", "0X00AB", "00"] {
            let resolved = resolve_with_peers(input, peers.clone())
                .await
                .expect("unique prefix should resolve");
            assert_eq!(resolved, PeerId(0x00ab_cdef_1234_5678), "input: {input}");
        }
    }

    #[fuchsia::test]
    async fn resolve_filters_classic_only_peers() {
        let peers = vec![
            peer(0xabcd_0000_0000_0001, Some(TechnologyType::Classic)),
            peer(0xabcd_0000_0000_0002, Some(TechnologyType::DualMode)),
            peer(0xbeef_0000_0000_0001, None),
            peer(0xcafe_0000_0000_0001, Some(TechnologyType::Classic)),
        ];

        let dual = resolve_with_peers("abcd", peers.clone())
            .await
            .expect("classic peer should not cause ambiguity with dual-mode peer");
        assert_eq!(dual, PeerId(0xabcd_0000_0000_0002));

        let unknown_tech = resolve_with_peers("beef", peers.clone())
            .await
            .expect("peer with technology None should match");
        assert_eq!(unknown_tech, PeerId(0xbeef_0000_0000_0001));

        let err = resolve_with_peers("cafe", peers)
            .await
            .expect_err("classic-only peer should not match");
        assert!(err.to_string().contains("no known LE peer matches id prefix \"cafe\""), "{err}");
    }

    #[fuchsia::test]
    async fn resolve_deduplicates_matching_peer_ids() {
        let peers = vec![
            peer(0xdead_beef_0000_0001, Some(TechnologyType::LowEnergy)),
            peer(0xdead_beef_0000_0001, Some(TechnologyType::DualMode)),
        ];

        let resolved = resolve_with_peers("dead", peers)
            .await
            .expect("duplicate entries for the same peer id should not be ambiguous");
        assert_eq!(resolved, PeerId(0xdead_beef_0000_0001));
    }

    #[fuchsia::test]
    async fn resolve_ambiguous_prefix_lists_sorted_matches() {
        let peers = vec![
            peer(0xabcd_0000_0000_0003, Some(TechnologyType::LowEnergy)),
            peer(0xabcd_0000_0000_0001, Some(TechnologyType::DualMode)),
            peer(0xabcd_0000_0000_0002, None),
        ];

        let err =
            resolve_with_peers("abcd", peers).await.expect_err("ambiguous prefix should fail");
        assert_eq!(
            err.to_string(),
            "ambiguous peer id prefix \"abcd\" matches: \
             abcd000000000001, abcd000000000002, abcd000000000003"
        );
    }

    #[fuchsia::test]
    async fn resolve_unmatched_prefix_errors() {
        let peers = vec![peer(0x1234_5678_9abc_def0, Some(TechnologyType::LowEnergy))];
        let err =
            resolve_with_peers("9999", peers).await.expect_err("unmatched prefix should fail");
        assert_eq!(err.to_string(), "no known LE peer matches id prefix \"9999\"");
    }

    #[fuchsia::test]
    async fn resolve_propagates_connect_access_error() {
        let err = resolve_peer_id("1234", || Err(format_err!("access unavailable")))
            .await
            .expect_err("connect_access error should propagate");
        assert!(err.to_string().contains("access unavailable"), "{err}");
    }

    #[fuchsia::test]
    async fn resolve_propagates_closed_access_channel() {
        let (proxy, stream) = create_proxy_and_stream::<AccessMarker>();
        drop(stream);
        let err = resolve_peer_id("1234", move || Ok(proxy))
            .await
            .expect_err("closed Access channel should fail");
        assert!(
            err.to_string().contains("Failed to query known peers from Access service"),
            "{err}"
        );
    }

    #[fuchsia::test]
    async fn resolve_drains_multiple_watch_peers_pages() {
        let mut page1 = vec![
            peer(0xaaaa_0000_0000_0001, Some(TechnologyType::LowEnergy)),
            peer(0xbbbb_0000_0000_0002, Some(TechnologyType::LowEnergy)),
        ];
        page1.extend(
            (0..(WATCH_PEERS_PAGE_SIZE - 2) as u64)
                .map(|i| peer(0x1000_0000_0000_0000 + i, Some(TechnologyType::LowEnergy))),
        );
        assert_eq!(page1.len(), WATCH_PEERS_PAGE_SIZE);

        let page2 = vec![
            peer(0xcccc_0000_0000_0001, Some(TechnologyType::LowEnergy)),
            peer(0xbbbb_0000_0000_0001, Some(TechnologyType::DualMode)),
        ];
        let pages = vec![(page1, vec![]), (page2, vec![0xaaaa_0000_0000_0001])];

        let from_page2 =
            resolve_with_pages("cccc", pages.clone()).await.expect("peer on page 2 should resolve");
        assert_eq!(from_page2, PeerId(0xcccc_0000_0000_0001));

        let removed_err = resolve_with_pages("aaaa", pages.clone())
            .await
            .expect_err("peer removed on page 2 should not match");
        assert_eq!(removed_err.to_string(), "no known LE peer matches id prefix \"aaaa\"");

        let ambiguous_err = resolve_with_pages("bbbb", pages)
            .await
            .expect_err("matches split across pages should be ambiguous");
        assert_eq!(
            ambiguous_err.to_string(),
            "ambiguous peer id prefix \"bbbb\" matches: bbbb000000000001, bbbb000000000002"
        );
    }

    #[fuchsia::test]
    fn resolve_exact_page_size_times_out_cleanly() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (proxy, mut stream) = create_proxy_and_stream::<AccessMarker>();
        let mut page1: Vec<Peer> = (0..(WATCH_PEERS_PAGE_SIZE - 1) as u64)
            .map(|i| peer(0x1000_0000_0000_0000 + i, Some(TechnologyType::LowEnergy)))
            .collect();
        page1.push(peer(0xfeed_0000_0000_0001, Some(TechnologyType::LowEnergy)));
        assert_eq!(page1.len(), WATCH_PEERS_PAGE_SIZE);

        let mut client_fut = Box::pin(resolve_peer_id("feed", move || Ok(proxy)));
        assert!(exec.run_until_stalled(&mut client_fut).is_pending());

        let Poll::Ready(Some(Ok(AccessRequest::WatchPeers { responder }))) =
            exec.run_until_stalled(&mut stream.next())
        else {
            panic!("expected initial WatchPeers request");
        };
        responder.send(&page1, &[]).expect("send first watch_peers page");

        assert!(exec.run_until_stalled(&mut client_fut).is_pending());
        let Poll::Ready(Some(Ok(AccessRequest::WatchPeers { responder: _pending_responder }))) =
            exec.run_until_stalled(&mut stream.next())
        else {
            panic!("expected follow-up WatchPeers request after full page");
        };

        exec.set_fake_time(fasync::MonotonicInstant::after(WATCH_PEERS_DRAIN_TIMEOUT));
        assert!(exec.wake_expired_timers());
        let Poll::Ready(result) = exec.run_until_stalled(&mut client_fut) else {
            panic!("expected resolve_peer_id to complete after drain timeout");
        };
        assert_eq!(
            result.expect("should resolve peer from first page"),
            PeerId(0xfeed_0000_0000_0001)
        );
    }
}
