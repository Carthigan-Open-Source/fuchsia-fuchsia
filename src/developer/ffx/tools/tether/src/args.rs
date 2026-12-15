// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! CLI argument definitions for `ffx tether`.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use argh::{ArgsInfo, FromArgValue, FromArgs};
use fdomain_fuchsia_hardware_network as fhw_net;

use crate::egress_policy::IpCidr;

/// Default target interface name (the `fnp` prefix exposes it to Android's
/// `FuchsiaNetworkProvider`).
pub const DEFAULT_INTERFACE_NAME: &str = "fnptun0";

/// Default L3 TUN MTU in bytes.
pub const DEFAULT_MTU: u32 = 1500;

/// Minimum supported IPv6 MTU in bytes (RFC 8200).
pub const MIN_MTU: u32 = 1280;

/// Maximum supported `fuchsia.net.tun` MTU in bytes.
pub const MAX_MTU: u32 = 16384;

/// Default UI / machine stats refresh interval in milliseconds.
pub const DEFAULT_UI_INTERVAL_MS: u64 = 1000;

/// Default port used when `--dns-upstream` specifies an IP without an explicit port.
const DEFAULT_DNS_PORT: u16 = crate::host_netstack::DNS_PORT.get();

/// IP address-family mode for the virtual reverse-tether link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IpVersionMode {
    /// Probe host IPv4 and IPv6 egress reachability automatically.
    #[default]
    Auto,
    /// Enable both IPv4 and IPv6 routes unconditionally.
    Dual,
    /// Enable IPv4 only and suppress `AAAA` DNS answers.
    V4,
    /// Enable IPv6 (with NAT64 fallback for guest IPv4 if needed).
    V6,
}

impl FromArgValue for IpVersionMode {
    fn from_arg_value(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "dual" => Ok(Self::Dual),
            "v4" | "ipv4" => Ok(Self::V4),
            "v6" | "ipv6" => Ok(Self::V6),
            other => {
                Err(format!("invalid --ip-version '{other}' (expected one of: auto, dual, v4, v6)"))
            }
        }
    }
}

/// Port class assigned to the virtual TUN port on the target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PortClassArg {
    #[default]
    Virtual,
    Ethernet,
}

impl PortClassArg {
    pub fn into_fidl(self) -> fhw_net::PortClass {
        match self {
            Self::Virtual => fhw_net::PortClass::Virtual,
            Self::Ethernet => fhw_net::PortClass::Ethernet,
        }
    }
}

impl FromArgValue for PortClassArg {
    fn from_arg_value(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "virtual" => Ok(Self::Virtual),
            "ethernet" => Ok(Self::Ethernet),
            other => {
                Err(format!("invalid --port-class '{other}' (expected 'virtual' or 'ethernet')"))
            }
        }
    }
}

/// Upstream DNS server address parsed from `IP` (defaulting to port 53) or
/// `IP:PORT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsUpstreamAddr(pub SocketAddr);

impl FromArgValue for DnsUpstreamAddr {
    fn from_arg_value(value: &str) -> Result<Self, String> {
        if let Ok(sock) = value.parse::<SocketAddr>() {
            return Ok(Self(sock));
        }
        if let Ok(ip) = value.parse::<IpAddr>() {
            return Ok(Self(SocketAddr::new(ip, DEFAULT_DNS_PORT)));
        }
        Err(format!("invalid --dns-upstream '{value}' (expected IP or IP:PORT)"))
    }
}

/// CLI CIDR wrapper implementing `FromArgValue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllowCidrArg(pub IpCidr);

impl FromArgValue for AllowCidrArg {
    fn from_arg_value(value: &str) -> Result<Self, String> {
        value.parse::<IpCidr>().map(Self).map_err(|e| e.to_string())
    }
}

fn parse_mtu(value: &str) -> Result<u32, String> {
    let mtu = value.parse::<u32>().map_err(|e| format!("invalid --mtu '{value}': {e}"))?;
    if !(MIN_MTU..=MAX_MTU).contains(&mtu) {
        return Err(format!("--mtu must be between {MIN_MTU} and {MAX_MTU} (got {mtu})"));
    }
    Ok(mtu)
}

fn parse_ui_interval(value: &str) -> Result<Duration, String> {
    let trimmed = value.trim();
    let (num_str, is_secs) = if let Some(ms) = trimmed.strip_suffix("ms") {
        (ms, false)
    } else if let Some(secs) = trimmed.strip_suffix('s') {
        (secs, true)
    } else {
        (trimmed, false)
    };
    let val =
        num_str.parse::<u64>().map_err(|e| format!("invalid --ui-interval '{value}': {e}"))?;
    if val == 0 {
        return Err("--ui-interval must be positive".to_string());
    }
    Ok(if is_secs { Duration::from_secs(val) } else { Duration::from_millis(val) })
}

fn default_interface_name() -> String {
    DEFAULT_INTERFACE_NAME.to_string()
}

fn default_ui_interval() -> Duration {
    Duration::from_millis(DEFAULT_UI_INTERVAL_MS)
}

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "tether",
    description = "Provide dual-stack reverse-tethered internet access to a Fuchsia target over FDomain.",
    example = "ffx tether\n\
               ffx --machine json tether --once\n\
               ffx tether --mtu 4096 --allow-host-port 8080"
)]
pub struct TetherCommand {
    /// target Netstack3 interface name (default: fnptun0)
    #[argh(option, default = "default_interface_name()")]
    pub interface_name: String,

    /// IP address family mode: auto, dual, v4, or v6 (default: auto)
    #[argh(option, default = "IpVersionMode::Auto")]
    pub ip_version: IpVersionMode,

    /// virtual L3 TUN MTU in bytes (1280..=16384, default: 1500)
    #[argh(option, from_str_fn(parse_mtu), default = "DEFAULT_MTU")]
    pub mtu: u32,

    /// path to ordered CIDR/port egress policy JSON (overrides ffx config tether.egress_policy)
    #[argh(option)]
    pub egress_policy: Option<PathBuf>,

    /// require an explicit egress policy file (via --egress-policy or tether.egress_policy)
    #[argh(switch)]
    pub require_egress_policy: bool,

    /// upstream DNS server override (IP or IP:PORT; repeatable)
    #[argh(option)]
    pub dns_upstream: Vec<DnsUpstreamAddr>,

    /// allow target connections to a specific host loopback port (repeatable)
    #[argh(option)]
    pub allow_host_port: Vec<u16>,

    /// allow target egress to an explicit CIDR override (repeatable; emits security warning)
    #[argh(option)]
    pub allow_cidr: Vec<AllowCidrArg>,

    /// disable automatic temporary suppression of unrouted fnp* interfaces (e.g. fnpethx30)
    #[argh(switch)]
    pub no_preempt_unrouted_fnp: bool,

    /// port class for the virtual TUN port: virtual or ethernet (default: virtual)
    #[argh(option, default = "PortClassArg::Virtual")]
    pub port_class: PortClassArg,

    /// exit on first target disconnect instead of retrying via RetryConnector
    #[argh(switch)]
    pub once: bool,

    /// suppress interactive terminal output and periodic stats updates
    #[argh(switch, short = 'q')]
    pub quiet: bool,

    /// live stats refresh interval in ms or seconds (e.g. 1000, 500ms, 1s; default: 1000ms)
    #[argh(option, short = 'i', from_str_fn(parse_ui_interval), default = "default_ui_interval()")]
    pub ui_interval: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn parses_defaults_and_overrides() {
        let cmd = TetherCommand::from_args(&["tether"], &[]).unwrap();
        assert_eq!(cmd.interface_name, "fnptun0");
        assert_eq!(cmd.ip_version, IpVersionMode::Auto);
        assert_eq!(cmd.mtu, 1500);
        assert_eq!(cmd.port_class, PortClassArg::Virtual);
        assert!(!cmd.once);
        assert!(!cmd.quiet);
        assert_eq!(cmd.ui_interval, Duration::from_secs(1));

        let custom = TetherCommand::from_args(
            &["tether"],
            &[
                "--interface-name",
                "fnptun1",
                "--ip-version",
                "dual",
                "--mtu",
                "4096",
                "--allow-host-port",
                "8080",
                "--allow-cidr",
                "192.168.10.0/24",
                "--dns-upstream",
                "8.8.8.8",
                "--port-class",
                "ethernet",
                "--once",
                "--ui-interval",
                "2s",
            ],
        )
        .unwrap();
        assert_eq!(custom.interface_name, "fnptun1");
        assert_eq!(custom.ip_version, IpVersionMode::Dual);
        assert_eq!(custom.mtu, 4096);
        assert_eq!(custom.allow_host_port, vec![8080]);
        assert_eq!(custom.allow_cidr.len(), 1);
        assert_eq!(custom.dns_upstream[0].0, net_declare::std_socket_addr!("8.8.8.8:53"));
        assert_eq!(custom.port_class, PortClassArg::Ethernet);
        assert!(custom.once);
        assert_eq!(custom.ui_interval, Duration::from_secs(2));
    }

    #[fuchsia::test]
    fn rejects_out_of_range_mtu_and_zero_interval() {
        assert!(TetherCommand::from_args(&["tether"], &["--mtu", "512"]).is_err());
        assert!(TetherCommand::from_args(&["tether"], &["--mtu", "32768"]).is_err());
        assert!(TetherCommand::from_args(&["tether"], &["--ui-interval", "0"]).is_err());
        assert!(TetherCommand::from_args(&["tether"], &["--ui-interval", "0ms"]).is_err());
        assert!(TetherCommand::from_args(&["tether"], &["--ui-interval", "0s"]).is_err());
        assert!(TetherCommand::from_args(&["tether"], &["--ip-version", "v5"]).is_err());
        let ms_cmd = TetherCommand::from_args(&["tether"], &["--ui-interval", "500ms"]).unwrap();
        assert_eq!(ms_cmd.ui_interval, Duration::from_millis(500));
    }
}
