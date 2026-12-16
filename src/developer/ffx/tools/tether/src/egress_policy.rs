// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Default-deny egress firewall, pluggable corporate CIDR policy engine, and
//! `netstack3_filter` rule compiler.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU16;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use net_declare::{net_subnet_v4, net_subnet_v6};
use net_types::ip::{Ipv4, Ipv4Addr as NetIpv4Addr, Ipv6, Ipv6Addr as NetIpv6Addr, Subnet};
use netstack3_core::filter::{
    Action, Hook, IpRoutines, NatRoutines, PacketMatcher, Routine, Routines, Rule,
    TransparentProxy, TransportProtocolMatcher,
};
use netstack3_core::ip::{AddressMatcher, AddressMatcherType, PortMatcher, SubnetMatcher};
use packet_formats::ip::{IpProto, Ipv4Proto, Ipv6Proto};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::host_netstack::bindings::{HostBindingsCtx, HostPacketMatcher};

const SUPPORTED_POLICY_VERSION: u32 = 1;
const DNS_PORT: u16 = 53;
const DNS_PORT_NONZERO: NonZeroU16 = NonZeroU16::new(DNS_PORT).unwrap();

/// Transport protocol matched by egress policy rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
    Icmp,
}

/// Errors produced when loading or parsing an egress policy.
#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("failed to read egress policy file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse egress policy JSON: {0}")]
    ParseJson(#[from] serde_json::Error),
    #[error("unsupported egress policy version {0} (expected {SUPPORTED_POLICY_VERSION})")]
    UnsupportedVersion(u32),
    #[error("invalid CIDR '{value}': {reason}")]
    InvalidCidr { value: String, reason: &'static str },
    #[error("invalid egress policy rule '{name}': {reason}")]
    InvalidRule { name: String, reason: &'static str },
}

/// Action taken by an egress policy rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow,
    Deny,
}

/// Default fallback action when no explicit policy rule matches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultAction {
    /// Deny all RFC1918/loopback/link-local/metadata/ULA/multicast/reserved
    /// ranges and allow public internet egress.
    #[default]
    AllowPublicOnly,
    /// Deny all egress unless matched by an explicit allow rule or override.
    DenyAll,
}

/// Decision returned by [`EgressPolicy::check_dns_answer_ip`] and
/// [`EgressPolicy::check_nat64_v6`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressDecision {
    Allow,
    Deny { rule: String },
}

impl EgressDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum IpCidrInner {
    V4(Subnet<NetIpv4Addr>),
    V6(Subnet<NetIpv6Addr>),
}

/// Validated IPv4 or IPv6 CIDR prefix backed by [`net_types::ip::Subnet`].
///
/// Network bits outside `prefix_len` are guaranteed to be zeroed and
/// `prefix_len` is bounded to `<= 32` (IPv4) or `<= 128` (IPv6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpCidr(IpCidrInner);

impl IpCidr {
    /// Creates an [`IpCidr`] directly from a validated IPv4 [`Subnet`].
    pub const fn from_v4_subnet(subnet: Subnet<NetIpv4Addr>) -> Self {
        Self(IpCidrInner::V4(subnet))
    }

    /// Creates an [`IpCidr`] directly from a validated IPv6 [`Subnet`].
    pub const fn from_v6_subnet(subnet: Subnet<NetIpv6Addr>) -> Self {
        Self(IpCidrInner::V6(subnet))
    }

    /// Creates an IPv4 CIDR prefix, masking any host bits beyond `prefix_len`.
    ///
    /// # Panics
    ///
    /// Panics if `prefix_len > 32`.
    pub fn new_v4(addr: Ipv4Addr, prefix_len: u8) -> Self {
        assert!(prefix_len <= 32, "IPv4 prefix length must be <= 32");
        let mask = if prefix_len == 0 { 0 } else { !0u32 << (32 - prefix_len) };
        let network = u32::from_be_bytes(addr.octets()) & mask;
        Self::from_v4_subnet(
            Subnet::new(NetIpv4Addr::new(network.to_be_bytes()), prefix_len)
                .expect("network bits are masked and prefix_len <= 32"),
        )
    }

    /// Creates an IPv6 CIDR prefix, masking any host bits beyond `prefix_len`.
    ///
    /// # Panics
    ///
    /// Panics if `prefix_len > 128`.
    pub fn new_v6(addr: Ipv6Addr, prefix_len: u8) -> Self {
        assert!(prefix_len <= 128, "IPv6 prefix length must be <= 128");
        let mask = if prefix_len == 0 { 0 } else { !0u128 << (128 - prefix_len) };
        let network = u128::from_be_bytes(addr.octets()) & mask;
        Self::from_v6_subnet(
            Subnet::new(NetIpv6Addr::from_bytes(network.to_be_bytes()), prefix_len)
                .expect("network bits are masked and prefix_len <= 128"),
        )
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.0, ip) {
            (IpCidrInner::V4(subnet), IpAddr::V4(v4)) => subnet.contains(&NetIpv4Addr::from(v4)),
            (IpCidrInner::V6(subnet), IpAddr::V6(v6)) => subnet.contains(&NetIpv6Addr::from(v6)),
            _ => false,
        }
    }

    fn as_v4_subnet(&self) -> Option<Subnet<NetIpv4Addr>> {
        match self.0 {
            IpCidrInner::V4(subnet) => Some(subnet),
            IpCidrInner::V6(_) => None,
        }
    }

    fn as_v6_subnet(&self) -> Option<Subnet<NetIpv6Addr>> {
        match self.0 {
            IpCidrInner::V6(subnet) => Some(subnet),
            IpCidrInner::V4(_) => None,
        }
    }
}

impl From<Subnet<NetIpv4Addr>> for IpCidr {
    fn from(subnet: Subnet<NetIpv4Addr>) -> Self {
        Self::from_v4_subnet(subnet)
    }
}

impl From<Subnet<NetIpv6Addr>> for IpCidr {
    fn from(subnet: Subnet<NetIpv6Addr>) -> Self {
        Self::from_v6_subnet(subnet)
    }
}

impl fmt::Display for IpCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            IpCidrInner::V4(subnet) => write!(f, "{subnet}"),
            IpCidrInner::V6(subnet) => write!(f, "{subnet}"),
        }
    }
}

impl FromStr for IpCidr {
    type Err = PolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr_str, prefix_str) = s.split_once('/').ok_or_else(|| PolicyError::InvalidCidr {
            value: s.to_string(),
            reason: "missing '/prefix' length",
        })?;
        let ip: IpAddr = addr_str.parse().map_err(|_| PolicyError::InvalidCidr {
            value: s.to_string(),
            reason: "invalid IP address",
        })?;
        let prefix_len: u8 = prefix_str.parse().map_err(|_| PolicyError::InvalidCidr {
            value: s.to_string(),
            reason: "invalid prefix length",
        })?;
        match ip {
            IpAddr::V4(v4) => {
                if prefix_len > 32 {
                    return Err(PolicyError::InvalidCidr {
                        value: s.to_string(),
                        reason: "IPv4 prefix length must be <= 32",
                    });
                }
                Ok(Self::new_v4(v4, prefix_len))
            }
            IpAddr::V6(v6) => {
                if prefix_len > 128 {
                    return Err(PolicyError::InvalidCidr {
                        value: s.to_string(),
                        reason: "IPv6 prefix length must be <= 128",
                    });
                }
                Ok(Self::new_v6(v6, prefix_len))
            }
        }
    }
}

/// Returns whether `addr` falls within the RFC 2544 synthetic NAT64 prefix
/// (`198.18.0.0/15`).
pub fn is_nat64_synthetic_v4(addr: Ipv4Addr) -> bool {
    NAT64_SYNTHETIC_V4_CIDR.contains(IpAddr::V4(addr))
}

/// Parameters controlling compilation of [`EgressPolicy`] into
/// `netstack3_filter` ingress and NAT routines.
#[derive(Debug, Clone)]
pub struct FilterCompileConfig {
    pub gateway_v4: Ipv4Addr,
    pub gateway_v6: Ipv6Addr,
    pub tcp_proxy_port: NonZeroU16,
    pub udp_tproxy_port: NonZeroU16,
    /// When `true` (IPv6-only host mode with synthetic NAT64), allow guest
    /// TCP/UDP traffic to `198.18.0.0/15` into the proxies so they can resolve
    /// mapped IPv6 destinations and enforce [`EgressPolicy::check_nat64_v6`]
    /// on the real IPv6 address.
    pub allow_nat64_prefix: bool,
    pub blocked_egress: Arc<AtomicU64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFileSchema {
    version: u32,
    #[serde(default)]
    default_action: DefaultAction,
    #[serde(default)]
    rules: Vec<PolicyRuleSchema>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyRuleSchema {
    name: String,
    action: RuleAction,
    cidrs: Vec<String>,
    #[serde(default)]
    protocols: Option<Vec<Protocol>>,
    #[serde(default)]
    ports: Option<Vec<u16>>,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    name: String,
    action: RuleAction,
    cidrs: Vec<IpCidr>,
    protocols: Option<Vec<Protocol>>,
    ports: Option<Vec<u16>>,
}

impl CompiledRule {
    fn matches_v6(&self, ip: Ipv6Addr, port: u16, proto: Protocol) -> bool {
        if !self.cidrs.iter().any(|cidr| cidr.contains(IpAddr::V6(ip))) {
            return false;
        }
        if let Some(protocols) = &self.protocols {
            if !protocols.contains(&proto) {
                return false;
            }
        }
        if let Some(ports) = &self.ports {
            if proto == Protocol::Icmp || !ports.contains(&port) {
                return false;
            }
        }
        true
    }
}

/// Synthetic NAT64 prefix (`198.18.0.0/15`, RFC 2544 benchmarking space).
const NAT64_SYNTHETIC_V4_CIDR: IpCidr = IpCidr::from_v4_subnet(net_subnet_v4!("198.18.0.0/15"));

/// Non-routable IPv4-mapped IPv6 prefix denied unconditionally on the IPv6 wire.
const IPV4_MAPPED_V6_CIDR: IpCidr = IpCidr::from_v6_subnet(net_subnet_v6!("::ffff:0:0/96"));

/// Deprecated IPv4-compatible IPv6 prefix (includes `::/128` and `::1/128`)
/// denied unconditionally on the IPv6 wire.
const IPV4_COMPATIBLE_V6_CIDR: IpCidr = IpCidr::from_v6_subnet(net_subnet_v6!("::/96"));

/// Hardcoded non-public IPv4 ranges denied by default under `AllowPublicOnly`.
const DEFAULT_DENY_V4: &[(&str, IpCidr)] = &[
    ("default_deny_v4_unspecified", IpCidr::from_v4_subnet(net_subnet_v4!("0.0.0.0/8"))),
    ("default_deny_v4_loopback", IpCidr::from_v4_subnet(net_subnet_v4!("127.0.0.0/8"))),
    (
        "default_deny_v4_link_local_metadata",
        IpCidr::from_v4_subnet(net_subnet_v4!("169.254.0.0/16")),
    ),
    ("default_deny_v4_rfc1918_10", IpCidr::from_v4_subnet(net_subnet_v4!("10.0.0.0/8"))),
    ("default_deny_v4_rfc1918_172", IpCidr::from_v4_subnet(net_subnet_v4!("172.16.0.0/12"))),
    ("default_deny_v4_rfc1918_192", IpCidr::from_v4_subnet(net_subnet_v4!("192.168.0.0/16"))),
    ("default_deny_v4_cgnat", IpCidr::from_v4_subnet(net_subnet_v4!("100.64.0.0/10"))),
    ("default_deny_v4_ietf_protocol", IpCidr::from_v4_subnet(net_subnet_v4!("192.0.0.0/24"))),
    ("default_deny_v4_test_net_1", IpCidr::from_v4_subnet(net_subnet_v4!("192.0.2.0/24"))),
    ("default_deny_v4_6to4_relay", IpCidr::from_v4_subnet(net_subnet_v4!("192.88.99.0/24"))),
    ("default_deny_v4_benchmarking", NAT64_SYNTHETIC_V4_CIDR),
    ("default_deny_v4_test_net_2", IpCidr::from_v4_subnet(net_subnet_v4!("198.51.100.0/24"))),
    ("default_deny_v4_test_net_3", IpCidr::from_v4_subnet(net_subnet_v4!("203.0.113.0/24"))),
    ("default_deny_v4_multicast", IpCidr::from_v4_subnet(net_subnet_v4!("224.0.0.0/4"))),
    // Broadcast (`255.255.255.255/32`) must precede reserved (`240.0.0.0/4`) so
    // it is not shadowed.
    ("default_deny_v4_broadcast", IpCidr::from_v4_subnet(net_subnet_v4!("255.255.255.255/32"))),
    ("default_deny_v4_reserved", IpCidr::from_v4_subnet(net_subnet_v4!("240.0.0.0/4"))),
];

/// Hardcoded non-public IPv6 ranges denied by default under `AllowPublicOnly`.
///
/// `::ffff:0:0/96` and `::/96` (including `::/128` and `::1/128`) are denied
/// unconditionally before `DEFAULT_DENY_V6` is evaluated.
const DEFAULT_DENY_V6: &[(&str, IpCidr)] = &[
    ("default_deny_v6_ipv4_translated", IpCidr::from_v6_subnet(net_subnet_v6!("::ffff:0:0:0/96"))),
    ("default_deny_v6_nat64_well_known", IpCidr::from_v6_subnet(net_subnet_v6!("64:ff9b::/96"))),
    ("default_deny_v6_nat64_local", IpCidr::from_v6_subnet(net_subnet_v6!("64:ff9b:1::/48"))),
    ("default_deny_v6_discard", IpCidr::from_v6_subnet(net_subnet_v6!("100::/64"))),
    ("default_deny_v6_teredo", IpCidr::from_v6_subnet(net_subnet_v6!("2001::/32"))),
    ("default_deny_v6_benchmarking", IpCidr::from_v6_subnet(net_subnet_v6!("2001:2::/48"))),
    ("default_deny_v6_orchid_v1", IpCidr::from_v6_subnet(net_subnet_v6!("2001:10::/28"))),
    ("default_deny_v6_orchid_v2", IpCidr::from_v6_subnet(net_subnet_v6!("2001:20::/28"))),
    ("default_deny_v6_documentation", IpCidr::from_v6_subnet(net_subnet_v6!("2001:db8::/32"))),
    ("default_deny_v6_6to4", IpCidr::from_v6_subnet(net_subnet_v6!("2002::/16"))),
    ("default_deny_v6_documentation_3fff", IpCidr::from_v6_subnet(net_subnet_v6!("3fff::/20"))),
    ("default_deny_v6_link_local", IpCidr::from_v6_subnet(net_subnet_v6!("fe80::/10"))),
    ("default_deny_v6_site_local", IpCidr::from_v6_subnet(net_subnet_v6!("fec0::/10"))),
    ("default_deny_v6_ula", IpCidr::from_v6_subnet(net_subnet_v6!("fc00::/7"))),
    ("default_deny_v6_multicast", IpCidr::from_v6_subnet(net_subnet_v6!("ff00::/8"))),
];

/// Compiled egress firewall policy enforced at two non-overlapping boundaries:
/// 1. Native `netstack3_filter` `IpRoutines::ingress` rules (authoritative for
///    all direct IPv4, direct IPv6, and `--allow-host-port` gateway traffic).
/// 2. DNS proxy `A`/`AAAA` record filtering ([`EgressPolicy::check_dns_answer_ip`])
///    and post-NAT64 IPv6 checking ([`EgressPolicy::check_nat64_v6`]) for
///    synthetic `198.18.0.0/15` flows whose real IPv6 destination cannot be
///    inspected by `netstack3_filter`.
#[derive(Debug, Clone)]
pub struct EgressPolicy {
    default_action: DefaultAction,
    rules: Vec<CompiledRule>,
    allow_host_ports: Vec<u16>,
    allow_cidrs: Vec<IpCidr>,
}

impl Default for EgressPolicy {
    fn default() -> Self {
        Self {
            default_action: DefaultAction::AllowPublicOnly,
            rules: Vec::new(),
            allow_host_ports: Vec::new(),
            allow_cidrs: Vec::new(),
        }
    }
}

impl EgressPolicy {
    /// Creates a default policy denying all private/loopback/metadata/ULA
    /// ranges and allowing public internet destinations.
    pub fn default_public_only() -> Self {
        Self::default()
    }

    /// Loads a policy JSON file from disk.
    pub fn from_file(path: &Path) -> Result<Self, PolicyError> {
        let contents = std::fs::read_to_string(path)
            .map_err(|source| PolicyError::Io { path: path.display().to_string(), source })?;
        Self::from_json_str(&contents)
    }

    /// Parses a policy from a JSON string.
    pub fn from_json_str(json: &str) -> Result<Self, PolicyError> {
        let schema: PolicyFileSchema = serde_json::from_str(json)?;
        if schema.version != SUPPORTED_POLICY_VERSION {
            return Err(PolicyError::UnsupportedVersion(schema.version));
        }
        let mut rules = Vec::with_capacity(schema.rules.len());
        for rule in schema.rules {
            if rule.cidrs.is_empty() {
                return Err(PolicyError::InvalidRule {
                    name: rule.name,
                    reason: "cidrs must not be empty",
                });
            }
            if rule.protocols.as_ref().is_some_and(Vec::is_empty) {
                return Err(PolicyError::InvalidRule {
                    name: rule.name,
                    reason: "protocols must not be empty when specified",
                });
            }
            if rule.ports.as_ref().is_some_and(Vec::is_empty) {
                return Err(PolicyError::InvalidRule {
                    name: rule.name,
                    reason: "ports must not be empty when specified",
                });
            }
            if rule.ports.is_some()
                && rule.protocols.as_ref().is_some_and(|p| p.contains(&Protocol::Icmp))
            {
                return Err(PolicyError::InvalidRule {
                    name: rule.name,
                    reason: "ports cannot be combined with icmp protocol",
                });
            }
            let mut cidrs = Vec::with_capacity(rule.cidrs.len());
            for cidr_str in rule.cidrs {
                cidrs.push(cidr_str.parse()?);
            }
            rules.push(CompiledRule {
                name: rule.name,
                action: rule.action,
                cidrs,
                protocols: rule.protocols,
                ports: rule.ports,
            });
        }
        Ok(Self {
            default_action: schema.default_action,
            rules,
            allow_host_ports: Vec::new(),
            allow_cidrs: Vec::new(),
        })
    }

    /// Adds explicit CLI `--allow-host-port` overrides permitting access to
    /// host loopback (`127.0.0.1` / `::1`) on those ports via the virtual
    /// gateway address.
    pub fn with_allow_host_ports(mut self, ports: Vec<u16>) -> Self {
        self.allow_host_ports = ports;
        self
    }

    /// Adds explicit CLI `--allow-cidr` overrides.
    pub fn with_allow_cidrs(mut self, cidrs: Vec<IpCidr>) -> Self {
        self.allow_cidrs = cidrs;
        self
    }

    /// Returns whether any explicit developer allow overrides were configured.
    pub fn has_cli_overrides(&self) -> bool {
        !self.allow_host_ports.is_empty() || !self.allow_cidrs.is_empty()
    }

    /// Evaluates whether a NAT64-translated IPv6 destination `(dst_ip, dst_port, proto)`
    /// is permitted.
    ///
    /// Direct IPv4, direct IPv6, and `--allow-host-port` gateway flows are
    /// enforced directly by the compiled `netstack3_filter` ingress routines.
    /// This method handles only synthetic `198.18.0.0/15` flows after the proxy
    /// resolves the mapped IPv6 peer, which `netstack3_filter` cannot observe.
    pub fn check_nat64_v6(
        &self,
        dst_ip: Ipv6Addr,
        dst_port: u16,
        proto: Protocol,
    ) -> EgressDecision {
        let ip = IpAddr::V6(dst_ip);
        if let Some(deny) = check_non_routable_v6_wire(ip) {
            return deny;
        }

        if self.allow_cidrs.iter().any(|cidr| cidr.contains(ip)) {
            return EgressDecision::Allow;
        }

        for rule in &self.rules {
            if rule.matches_v6(dst_ip, dst_port, proto) {
                return match rule.action {
                    RuleAction::Allow => EgressDecision::Allow,
                    RuleAction::Deny => EgressDecision::Deny { rule: rule.name.clone() },
                };
            }
        }

        self.check_default(ip)
    }

    /// Evaluates whether an IP address returned in a DNS `A`/`AAAA` record is
    /// permitted to be returned to the target.
    pub fn check_dns_answer_ip(&self, ip: IpAddr) -> EgressDecision {
        if let Some(deny) = check_non_routable_v6_wire(ip) {
            return deny;
        }

        if self.allow_cidrs.iter().any(|cidr| cidr.contains(ip)) {
            return EgressDecision::Allow;
        }

        // Ordered policy file rules (first-match wins):
        // - Any matching Allow rule (even if port/protocol-scoped) permits
        //   returning the IP at DNS time; port and protocol constraints are
        //   enforced by `netstack3_filter` (or `check_nat64_v6` for NAT64).
        // - Only IP-wide Deny rules (no port/protocol restriction) block the IP
        //   at DNS time so a port-specific deny does not prevent resolving
        //   allowed ports on the same host.
        for rule in &self.rules {
            if !rule.cidrs.iter().any(|cidr| cidr.contains(ip)) {
                continue;
            }
            match rule.action {
                RuleAction::Allow => return EgressDecision::Allow,
                RuleAction::Deny if rule.ports.is_none() && rule.protocols.is_none() => {
                    return EgressDecision::Deny { rule: rule.name.clone() };
                }
                RuleAction::Deny => {}
            }
        }

        self.check_default(ip)
    }

    fn check_default(&self, ip: IpAddr) -> EgressDecision {
        match self.default_action {
            DefaultAction::DenyAll => EgressDecision::Deny { rule: "default_deny_all".to_string() },
            DefaultAction::AllowPublicOnly => {
                let deny_list = match ip {
                    IpAddr::V4(_) => DEFAULT_DENY_V4,
                    IpAddr::V6(_) => DEFAULT_DENY_V6,
                };
                for (name, cidr) in deny_list {
                    if cidr.contains(ip) {
                        return EgressDecision::Deny { rule: (*name).to_string() };
                    }
                }
                EgressDecision::Allow
            }
        }
    }

    /// Compiles this egress policy and the NAT/TPROXY proxy dispatch pipeline into
    /// native `netstack3_filter` IPv4 and IPv6 routines.
    ///
    /// Pipeline structure for both IPv4 and IPv6:
    /// - `IpRoutines::ingress` routine 1 (Egress Firewall): allows direct
    ///   gateway services (ICMP echo, `:53`, `--allow-host-port`), drops all
    ///   other gateway ports, applies IP-version-specific pre-override rules
    ///   (TCP/UDP NAT64 `198.18.0.0/15` on IPv4; unconditional `::ffff:0:0/96`
    ///   and `::/96` drops on IPv6), then evaluates CLI `--allow-cidr`, ordered
    ///   policy `rules[]`, and `default_action`.
    /// - `IpRoutines::ingress` routine 2 (UDP TPROXY): dispatches UDP/53 to
    ///   `(gateway, 53)` and all other allowed UDP to `(gateway, udp_tproxy_port)`
    ///   via `Action::TransparentProxy(LocalAddrAndPort(..))`, preserving original
    ///   destination addresses and avoiding conntrack port-53 collisions.
    /// - `NatRoutines::ingress` routine 1 (TCP Redirect): leaves direct gateway
    ///   TCP/53 untouched, redirects all other TCP/53 to `:53`, and redirects
    ///   all remaining TCP to `tcp_proxy_port`.
    pub fn compile_netstack3_filter_routines(
        &self,
        config: &FilterCompileConfig,
    ) -> (Routines<Ipv4, HostBindingsCtx, ()>, Routines<Ipv6, HostBindingsCtx, ()>) {
        (self.compile_routines::<Ipv4>(config), self.compile_routines::<Ipv6>(config))
    }

    fn compile_routines<I: FilterCompileIpExt>(
        &self,
        config: &FilterCompileConfig,
    ) -> Routines<I, HostBindingsCtx, ()> {
        let gateway_net = I::gateway_addr(config);
        let gateway_subnet =
            Subnet::new(gateway_net, I::HOST_PREFIX_LEN).expect("host prefix subnet is valid");
        let gateway_matcher = || subnet_address_matcher(gateway_subnet);

        // Routine 1: Egress firewall.
        let mut firewall_rules: Vec<Rule<I, HostBindingsCtx, ()>> = Vec::new();

        // 1. Direct gateway services: native ICMP echo, DNS (:53), and explicit
        //    --allow-host-port TCP/UDP.
        firewall_rules.push(make_rule(
            PacketMatcher {
                dst_address: Some(gateway_matcher()),
                transport_protocol: Some(TransportProtocolMatcher {
                    proto: I::icmp_proto(),
                    src_port: None,
                    dst_port: None,
                }),
                ..Default::default()
            },
            Action::Accept,
        ));
        for proto in [IpProto::Udp, IpProto::Tcp] {
            firewall_rules.push(make_rule(
                PacketMatcher {
                    dst_address: Some(gateway_matcher()),
                    transport_protocol: Some(TransportProtocolMatcher {
                        proto: I::ip_proto(proto),
                        src_port: None,
                        dst_port: Some(exact_port_matcher(DNS_PORT)),
                    }),
                    ..Default::default()
                },
                Action::Accept,
            ));
        }
        for &port in &self.allow_host_ports {
            for proto in [IpProto::Tcp, IpProto::Udp] {
                firewall_rules.push(make_rule(
                    PacketMatcher {
                        dst_address: Some(gateway_matcher()),
                        transport_protocol: Some(TransportProtocolMatcher {
                            proto: I::ip_proto(proto),
                            src_port: None,
                            dst_port: Some(exact_port_matcher(port)),
                        }),
                        ..Default::default()
                    },
                    Action::Accept,
                ));
            }
        }
        // Drop any other packet addressed directly to the virtual gateway so
        // broad allow rules (e.g. `--allow-cidr 10.0.0.0/8`) cannot expose
        // arbitrary host loopback ports or internal proxy listener ports.
        firewall_rules.push(make_rule(
            PacketMatcher {
                dst_address: Some(gateway_matcher()),
                external_matcher: Some(HostPacketMatcher::count_blocked(
                    Arc::clone(&config.blocked_egress),
                    "deny_gateway_port",
                )),
                ..Default::default()
            },
            Action::Drop,
        ));

        // 2. IP-version-specific pre-override rules (NAT64 TCP/UDP accept on v4;
        //    unconditional ::ffff:0:0/96 and ::/96 wire drops on v6).
        I::push_pre_override_rules(config, &mut firewall_rules);

        // 3. Explicit CLI --allow-cidr overrides.
        for cidr in &self.allow_cidrs {
            if let Some(subnet) = I::cidr_subnet(cidr) {
                firewall_rules.push(make_rule(
                    PacketMatcher {
                        dst_address: Some(subnet_address_matcher(subnet)),
                        ..Default::default()
                    },
                    Action::Accept,
                ));
            }
        }

        // 4. Ordered policy file rules (first-match wins).
        for rule in &self.rules {
            let subnets: Vec<Subnet<I::Addr>> =
                rule.cidrs.iter().filter_map(I::cidr_subnet).collect();
            if subnets.is_empty() {
                continue;
            }
            let transport_matchers = expand_transport_matchers::<I>(&rule.protocols, &rule.ports);
            for subnet in subnets {
                for transport in &transport_matchers {
                    let (action, external_matcher) = match rule.action {
                        RuleAction::Allow => (Action::Accept, None),
                        RuleAction::Deny => (
                            Action::Drop,
                            Some(HostPacketMatcher::count_blocked(
                                Arc::clone(&config.blocked_egress),
                                rule.name.clone(),
                            )),
                        ),
                    };
                    firewall_rules.push(make_rule(
                        PacketMatcher {
                            dst_address: Some(subnet_address_matcher(subnet)),
                            transport_protocol: transport.clone(),
                            external_matcher,
                            ..Default::default()
                        },
                        action,
                    ));
                }
            }
        }

        // 5. Default fallback action.
        match self.default_action {
            DefaultAction::AllowPublicOnly => {
                for &(name, cidr) in I::default_deny_table() {
                    if let Some(subnet) = I::cidr_subnet(&cidr) {
                        firewall_rules.push(make_rule(
                            PacketMatcher {
                                dst_address: Some(subnet_address_matcher(subnet)),
                                external_matcher: Some(HostPacketMatcher::count_blocked(
                                    Arc::clone(&config.blocked_egress),
                                    name,
                                )),
                                ..Default::default()
                            },
                            Action::Drop,
                        ));
                    }
                }
            }
            DefaultAction::DenyAll => {
                firewall_rules.push(make_rule(
                    PacketMatcher {
                        external_matcher: Some(HostPacketMatcher::count_blocked(
                            Arc::clone(&config.blocked_egress),
                            "default_deny_all",
                        )),
                        ..Default::default()
                    },
                    Action::Drop,
                ));
            }
        }

        // Routine 2: UDP TPROXY dispatch (runs only if Routine 1 accepted).
        // Both UDP/53 DNS and general UDP use TransparentProxy so original
        // destination addresses are preserved in UdpPacketMeta without creating
        // colliding conntrack entries.
        let udp_tproxy_rules = vec![
            make_rule(
                PacketMatcher {
                    transport_protocol: Some(TransportProtocolMatcher {
                        proto: I::ip_proto(IpProto::Udp),
                        src_port: None,
                        dst_port: Some(exact_port_matcher(DNS_PORT)),
                    }),
                    ..Default::default()
                },
                Action::TransparentProxy(TransparentProxy::LocalAddrAndPort(
                    gateway_net,
                    DNS_PORT_NONZERO,
                )),
            ),
            make_rule(
                PacketMatcher {
                    transport_protocol: Some(TransportProtocolMatcher {
                        proto: I::ip_proto(IpProto::Udp),
                        src_port: None,
                        dst_port: None,
                    }),
                    ..Default::default()
                },
                Action::TransparentProxy(TransparentProxy::LocalAddrAndPort(
                    gateway_net,
                    config.udp_tproxy_port,
                )),
            ),
        ];

        // NAT INGRESS: TCP/53 DNS redirect + general TCP redirect to local proxy listener.
        let nat_ingress_rules = vec![
            make_rule(
                PacketMatcher {
                    dst_address: Some(gateway_matcher()),
                    transport_protocol: Some(TransportProtocolMatcher {
                        proto: I::ip_proto(IpProto::Tcp),
                        src_port: None,
                        dst_port: Some(exact_port_matcher(DNS_PORT)),
                    }),
                    ..Default::default()
                },
                Action::Accept,
            ),
            make_rule(
                PacketMatcher {
                    transport_protocol: Some(TransportProtocolMatcher {
                        proto: I::ip_proto(IpProto::Tcp),
                        src_port: None,
                        dst_port: Some(exact_port_matcher(DNS_PORT)),
                    }),
                    ..Default::default()
                },
                Action::Redirect { dst_port: Some(DNS_PORT_NONZERO..=DNS_PORT_NONZERO) },
            ),
            make_rule(
                PacketMatcher {
                    transport_protocol: Some(TransportProtocolMatcher {
                        proto: I::ip_proto(IpProto::Tcp),
                        src_port: None,
                        dst_port: None,
                    }),
                    ..Default::default()
                },
                Action::Redirect { dst_port: Some(config.tcp_proxy_port..=config.tcp_proxy_port) },
            ),
        ];

        Routines {
            ip: IpRoutines {
                ingress: Hook {
                    routines: vec![
                        Routine { rules: firewall_rules },
                        Routine { rules: udp_tproxy_rules },
                    ],
                },
                ..Default::default()
            },
            nat: NatRoutines {
                ingress: Hook { routines: vec![Routine { rules: nat_ingress_rules }] },
                ..Default::default()
            },
        }
    }
}

fn check_non_routable_v6_wire(ip: IpAddr) -> Option<EgressDecision> {
    let IpAddr::V6(v6) = ip else {
        return None;
    };
    if IPV4_MAPPED_V6_CIDR.contains(IpAddr::V6(v6)) {
        return Some(EgressDecision::Deny { rule: "default_deny_v6_ipv4_mapped".to_string() });
    }
    if IPV4_COMPATIBLE_V6_CIDR.contains(IpAddr::V6(v6)) {
        return Some(EgressDecision::Deny { rule: "default_deny_v6_ipv4_compatible".to_string() });
    }
    None
}

trait FilterCompileIpExt: packet_formats::ip::IpExt {
    const HOST_PREFIX_LEN: u8;

    fn gateway_addr(config: &FilterCompileConfig) -> Self::Addr;
    fn cidr_subnet(cidr: &IpCidr) -> Option<Subnet<Self::Addr>>;
    fn ip_proto(proto: IpProto) -> Self::Proto;
    fn icmp_proto() -> Self::Proto;
    fn default_deny_table() -> &'static [(&'static str, IpCidr)];
    fn push_pre_override_rules(
        config: &FilterCompileConfig,
        rules: &mut Vec<Rule<Self, HostBindingsCtx, ()>>,
    );
}

impl FilterCompileIpExt for Ipv4 {
    const HOST_PREFIX_LEN: u8 = 32;

    fn gateway_addr(config: &FilterCompileConfig) -> NetIpv4Addr {
        NetIpv4Addr::new(config.gateway_v4.octets())
    }

    fn cidr_subnet(cidr: &IpCidr) -> Option<Subnet<NetIpv4Addr>> {
        cidr.as_v4_subnet()
    }

    fn ip_proto(proto: IpProto) -> Ipv4Proto {
        Ipv4Proto::Proto(proto)
    }

    fn icmp_proto() -> Ipv4Proto {
        Ipv4Proto::Icmp
    }

    fn default_deny_table() -> &'static [(&'static str, IpCidr)] {
        DEFAULT_DENY_V4
    }

    fn push_pre_override_rules(
        config: &FilterCompileConfig,
        rules: &mut Vec<Rule<Ipv4, HostBindingsCtx, ()>>,
    ) {
        // When IPv6-only NAT64 synthesis is active, allow guest TCP/UDP traffic
        // to the synthetic 198.18.0.0/15 range into the proxies, which resolve
        // the mapped IPv6 destination and enforce `check_nat64_v6`.
        // Scoped strictly to TCP and UDP so non-proxied protocols (e.g. ICMP)
        // still hit `default_deny_v4_benchmarking` / `DenyAll`.
        if config.allow_nat64_prefix {
            let nat64_subnet =
                NAT64_SYNTHETIC_V4_CIDR.as_v4_subnet().expect("NAT64 prefix is IPv4");
            for proto in [IpProto::Tcp, IpProto::Udp] {
                rules.push(make_rule(
                    PacketMatcher {
                        dst_address: Some(subnet_address_matcher(nat64_subnet)),
                        transport_protocol: Some(TransportProtocolMatcher {
                            proto: Ipv4Proto::Proto(proto),
                            src_port: None,
                            dst_port: None,
                        }),
                        ..Default::default()
                    },
                    Action::Accept,
                ));
            }
        }
    }
}

impl FilterCompileIpExt for Ipv6 {
    const HOST_PREFIX_LEN: u8 = 128;

    fn gateway_addr(config: &FilterCompileConfig) -> NetIpv6Addr {
        NetIpv6Addr::from_bytes(config.gateway_v6.octets())
    }

    fn cidr_subnet(cidr: &IpCidr) -> Option<Subnet<NetIpv6Addr>> {
        cidr.as_v6_subnet()
    }

    fn ip_proto(proto: IpProto) -> Ipv6Proto {
        Ipv6Proto::Proto(proto)
    }

    fn icmp_proto() -> Ipv6Proto {
        Ipv6Proto::Icmpv6
    }

    fn default_deny_table() -> &'static [(&'static str, IpCidr)] {
        DEFAULT_DENY_V6
    }

    fn push_pre_override_rules(
        config: &FilterCompileConfig,
        rules: &mut Vec<Rule<Ipv6, HostBindingsCtx, ()>>,
    ) {
        // Unconditionally drop IPv4-mapped (::ffff:0:0/96) and deprecated
        // IPv4-compatible (::/96) destinations before NAT/TPROXY:
        // netstack3-core rejects IPv4-mapped destinations at socket demux, but
        // NatRoutines::ingress Redirect and UDP TransparentProxy rewrite the
        // demux target to the gateway before demux runs, and netstack3-core
        // does not reject deprecated IPv4-compatible (::/96) addresses.
        for (name, cidr) in [
            ("default_deny_v6_ipv4_mapped", IPV4_MAPPED_V6_CIDR),
            ("default_deny_v6_ipv4_compatible", IPV4_COMPATIBLE_V6_CIDR),
        ] {
            if let Some(subnet) = cidr.as_v6_subnet() {
                rules.push(make_rule(
                    PacketMatcher {
                        dst_address: Some(subnet_address_matcher(subnet)),
                        external_matcher: Some(HostPacketMatcher::count_blocked(
                            Arc::clone(&config.blocked_egress),
                            name,
                        )),
                        ..Default::default()
                    },
                    Action::Drop,
                ));
            }
        }
    }
}

fn make_rule<I: packet_formats::ip::IpExt>(
    matcher: PacketMatcher<I, HostBindingsCtx>,
    action: Action<I, HostBindingsCtx, ()>,
) -> Rule<I, HostBindingsCtx, ()> {
    Rule { matcher, action, validation_info: () }
}

fn exact_port_matcher(port: u16) -> PortMatcher {
    PortMatcher { range: port..=port, invert: false }
}

fn subnet_address_matcher<A: net_types::ip::IpAddress>(subnet: Subnet<A>) -> AddressMatcher<A> {
    AddressMatcher { matcher: AddressMatcherType::Subnet(SubnetMatcher(subnet)), invert: false }
}

fn expand_transport_matchers<I: FilterCompileIpExt>(
    protocols: &Option<Vec<Protocol>>,
    ports: &Option<Vec<u16>>,
) -> Vec<Option<TransportProtocolMatcher<I::Proto>>> {
    match (protocols, ports) {
        (None, None) => vec![None],
        (None, Some(ports)) => {
            let mut out = Vec::with_capacity(ports.len() * 2);
            for &port in ports {
                for proto in [IpProto::Tcp, IpProto::Udp] {
                    out.push(Some(TransportProtocolMatcher {
                        proto: I::ip_proto(proto),
                        src_port: None,
                        dst_port: Some(exact_port_matcher(port)),
                    }));
                }
            }
            out
        }
        (Some(protocols), None) => protocols
            .iter()
            .map(|proto| {
                let wire_proto = match proto {
                    Protocol::Tcp => I::ip_proto(IpProto::Tcp),
                    Protocol::Udp => I::ip_proto(IpProto::Udp),
                    Protocol::Icmp => I::icmp_proto(),
                };
                Some(TransportProtocolMatcher { proto: wire_proto, src_port: None, dst_port: None })
            })
            .collect(),
        (Some(protocols), Some(ports)) => {
            let mut out = Vec::new();
            for proto in protocols {
                let wire_proto = match proto {
                    Protocol::Tcp => I::ip_proto(IpProto::Tcp),
                    Protocol::Udp => I::ip_proto(IpProto::Udp),
                    Protocol::Icmp => continue,
                };
                for &port in ports {
                    out.push(Some(TransportProtocolMatcher {
                        proto: wire_proto,
                        src_port: None,
                        dst_port: Some(exact_port_matcher(port)),
                    }));
                }
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::SocketAddr;
    use std::num::{NonZeroU64, NonZeroUsize};
    use std::sync::atomic::Ordering;

    use net_declare::{net_ip_v4, net_ip_v6, std_ip, std_ip_v4, std_ip_v6, std_socket_addr};
    use net_types::ip::{AddrSubnet, IpVersion as NetIpVersion, Mtu};
    use net_types::{SpecifiedAddr, Witness as _, ZonedAddr};
    use netstack3_core::device::{
        DeviceId, PureIpDevice, PureIpDeviceCreationProperties, PureIpDeviceId,
        PureIpDeviceReceiveFrameMetadata,
    };
    use netstack3_core::ip::{
        IidSecret, IpDeviceConfigurationUpdate, Ipv4DeviceConfigurationUpdate,
        Ipv6DeviceConfigurationUpdate,
    };
    use netstack3_core::routes::{Entry, Generation, Metric, RawMetric, RoutePreference};
    use netstack3_core::tcp::OriginalDestinationError;
    use netstack3_core::{
        ChecksumOffloadSpec, NetworkParsingContext, RngContext as _, StackState, StackStateBuilder,
    };
    use packet::{
        Buf, NestableSerializer as _, NoOpSerializationContext, ParseBuffer as _, Serializer as _,
    };
    use packet_formats::icmp::{
        IcmpEchoRequest, IcmpPacketBuilder, IcmpZeroCode, Icmpv4MessageType, Icmpv6MessageType,
    };
    use packet_formats::ip::IpPacket as _;
    use packet_formats::ipv4::{Ipv4Packet, Ipv4PacketBuilder};
    use packet_formats::ipv6::{Ipv6Packet, Ipv6PacketBuilder};
    use packet_formats::tcp::{TcpParseArgs, TcpSegment, TcpSegmentBuilder};
    use packet_formats::udp::UdpPacketBuilder;
    use tokio::sync::{Notify, mpsc};

    use crate::host_netstack::bindings::{
        HostDeviceId, HostDeviceState, HostTcpSocketConfig, ReceivedUdpDatagram,
        UdpSocketExternalData, VecBufAllocator,
    };
    use crate::transport::IpFrame;

    fn matches_subnet<A: net_types::ip::IpAddress + PartialEq>(
        dst_address: &Option<AddressMatcher<A>>,
        expected: Subnet<A>,
    ) -> bool {
        matches!(
            dst_address,
            Some(AddressMatcher {
                matcher: AddressMatcherType::Subnet(SubnetMatcher(subnet)),
                invert: false,
            }) if *subnet == expected
        )
    }

    fn assert_routines_install_cleanly(
        v4: Routines<Ipv4, HostBindingsCtx, ()>,
        v6: Routines<Ipv6, HostBindingsCtx, ()>,
    ) {
        let (tx_frames, _rx_frames) = mpsc::channel(1);
        let mut bindings_ctx = HostBindingsCtx::new(tx_frames);
        let mut builder = StackStateBuilder::default();
        let _ = builder
            .ipv6_builder()
            .slaac_stable_secret_key(IidSecret::new_random(&mut bindings_ctx.rng()));
        let core_ctx = builder.build_with_ctx(&mut bindings_ctx);
        core_ctx
            .api(&mut bindings_ctx)
            .filter()
            .set_filter_state(v4, v6)
            .expect("compiled routines must pass netstack3 filter validation");
    }

    fn test_compile_config(allow_nat64_prefix: bool) -> FilterCompileConfig {
        FilterCompileConfig {
            gateway_v4: std_ip_v4!("10.0.2.2"),
            gateway_v6: std_ip_v6!("fd00:f0c5:1a::1"),
            tcp_proxy_port: NonZeroU16::new(15001).unwrap(),
            udp_tproxy_port: NonZeroU16::new(15002).unwrap(),
            allow_nat64_prefix,
            blocked_egress: Arc::new(AtomicU64::new(0)),
        }
    }

    #[fuchsia::test]
    fn default_denies_all_non_public_v4_and_v6_ranges() {
        let policy = EgressPolicy::default_public_only();
        let denied_addrs = [
            std_ip!("0.0.0.1"),
            std_ip!("127.0.0.1"),
            std_ip!("127.1.2.3"),
            std_ip!("169.254.169.254"),
            std_ip!("10.0.0.1"),
            std_ip!("172.16.5.4"),
            std_ip!("172.31.255.254"),
            std_ip!("192.168.1.1"),
            std_ip!("100.64.0.1"),
            std_ip!("100.127.255.254"),
            std_ip!("192.0.0.1"),
            std_ip!("192.0.2.1"),
            std_ip!("192.88.99.1"),
            std_ip!("198.18.0.1"),
            std_ip!("198.19.255.254"),
            std_ip!("198.51.100.1"),
            std_ip!("203.0.113.1"),
            std_ip!("224.0.0.1"),
            std_ip!("240.0.0.1"),
            std_ip!("255.255.255.255"),
            std_ip!("::"),
            std_ip!("::1"),
            std_ip!("::ffff:0:127.0.0.1"),
            std_ip!("64:ff9b::127.0.0.1"),
            std_ip!("64:ff9b:1::1"),
            std_ip!("100::1"),
            std_ip!("2001::1"),
            std_ip!("2001:2::1"),
            std_ip!("2001:10::1"),
            std_ip!("2001:20::1"),
            std_ip!("2001:db8::1"),
            std_ip!("2002:7f00:1::1"),
            std_ip!("3fff::1"),
            std_ip!("fe80::1"),
            std_ip!("fec0::1"),
            std_ip!("fc00::1"),
            std_ip!("fd00:f0c5:1a::1"),
            std_ip!("ff02::1"),
        ];
        for ip in denied_addrs {
            assert!(
                !policy.check_dns_answer_ip(ip).is_allowed(),
                "expected DNS answer {ip} to be denied"
            );
            if let IpAddr::V6(v6) = ip {
                assert!(
                    !policy.check_nat64_v6(v6, 443, Protocol::Tcp).is_allowed(),
                    "expected NAT64 IPv6 {ip} to be denied"
                );
            }
        }

        // Verify broadcast is matched specifically rather than shadowed by 240.0.0.0/4.
        assert_eq!(
            policy.check_dns_answer_ip(std_ip!("255.255.255.255")),
            EgressDecision::Deny { rule: "default_deny_v4_broadcast".to_string() }
        );
        assert_eq!(
            policy.check_dns_answer_ip(std_ip!("240.0.0.1")),
            EgressDecision::Deny { rule: "default_deny_v4_reserved".to_string() }
        );

        let allowed_addrs = [
            std_ip!("8.8.8.8"),
            std_ip!("1.1.1.1"),
            std_ip!("93.184.216.34"),
            std_ip!("2001:4860:4860::8888"),
        ];
        for ip in allowed_addrs {
            assert!(
                policy.check_dns_answer_ip(ip).is_allowed(),
                "expected DNS answer {ip} to be allowed"
            );
            if let IpAddr::V6(v6) = ip {
                assert!(
                    policy.check_nat64_v6(v6, 443, Protocol::Tcp).is_allowed(),
                    "expected NAT64 IPv6 {ip} to be allowed"
                );
            }
        }
    }

    #[fuchsia::test]
    fn ipv4_mapped_and_compatible_ipv6_denied_consistently_with_wire_filter() {
        let policy = EgressPolicy::default_public_only();
        let non_routable_v6 = [
            std_ip_v6!("::ffff:127.0.0.1"),
            std_ip_v6!("::ffff:169.254.169.254"),
            std_ip_v6!("::ffff:10.0.0.1"),
            std_ip_v6!("::ffff:192.168.1.1"),
            std_ip_v6!("::ffff:8.8.8.8"),
            std_ip_v6!("::127.0.0.1"),
            std_ip_v6!("::169.254.169.254"),
            std_ip_v6!("::10.0.0.1"),
            std_ip_v6!("::8.8.8.8"),
            std_ip_v6!("::1"),
        ];
        for v6 in non_routable_v6 {
            assert!(
                !policy.check_nat64_v6(v6, 443, Protocol::Tcp).is_allowed(),
                "mapped/compatible IPv6 {v6} must be denied"
            );
            assert!(
                !policy.check_dns_answer_ip(IpAddr::V6(v6)).is_allowed(),
                "DNS mapped/compatible IPv6 {v6} must be denied"
            );
        }
    }

    #[fuchsia::test]
    fn ordered_json_policy_rules_and_cli_overrides() {
        let json = r#"{
            "version": 1,
            "default_action": "allow_public_only",
            "rules": [
                {
                    "name": "block_corp_v6",
                    "action": "deny",
                    "cidrs": ["2620:0:1000::/40"]
                },
                {
                    "name": "allow_specific_https_v4",
                    "action": "allow",
                    "cidrs": ["10.200.0.0/16"],
                    "protocols": ["tcp"],
                    "ports": [443]
                },
                {
                    "name": "allow_specific_https_v6",
                    "action": "allow",
                    "cidrs": ["fd12:3456::/32"],
                    "protocols": ["tcp"],
                    "ports": [443]
                },
                {
                    "name": "allow_ports_only_v6",
                    "action": "allow",
                    "cidrs": ["fd23:4567::/32"],
                    "ports": [8443]
                }
            ]
        }"#;
        let policy = EgressPolicy::from_json_str(json)
            .unwrap()
            .with_allow_host_ports(vec![8080])
            .with_allow_cidrs(vec![
                IpCidr::from(net_subnet_v4!("192.168.99.0/24")),
                IpCidr::from(net_subnet_v6!("fd99::/32")),
            ]);

        // Corp v6 denied by rule for both NAT64 and DNS.
        assert_eq!(
            policy.check_nat64_v6(std_ip_v6!("2620:0:1000::1"), 443, Protocol::Tcp),
            EgressDecision::Deny { rule: "block_corp_v6".to_string() }
        );
        assert_eq!(
            policy.check_dns_answer_ip(std_ip!("2620:0:1000::1")),
            EgressDecision::Deny { rule: "block_corp_v6".to_string() }
        );

        // Explicitly allowed internal CIDRs on TCP/443 permit DNS resolution;
        // NAT64 enforces port/protocol scoping for IPv6.
        assert!(policy.check_dns_answer_ip(std_ip!("10.200.1.5")).is_allowed());
        assert!(policy.check_dns_answer_ip(std_ip!("fd12:3456::1")).is_allowed());
        assert!(policy.check_nat64_v6(std_ip_v6!("fd12:3456::1"), 443, Protocol::Tcp).is_allowed());
        assert!(!policy.check_nat64_v6(std_ip_v6!("fd12:3456::1"), 80, Protocol::Tcp).is_allowed());
        assert!(
            !policy.check_nat64_v6(std_ip_v6!("fd12:3456::1"), 443, Protocol::Udp).is_allowed()
        );

        // Ports-only rule matches TCP and UDP, but rejects ICMP (matching wire filter).
        assert!(
            policy.check_nat64_v6(std_ip_v6!("fd23:4567::1"), 8443, Protocol::Tcp).is_allowed()
        );
        assert!(
            policy.check_nat64_v6(std_ip_v6!("fd23:4567::1"), 8443, Protocol::Udp).is_allowed()
        );
        assert!(
            !policy.check_nat64_v6(std_ip_v6!("fd23:4567::1"), 8443, Protocol::Icmp).is_allowed()
        );

        // Explicit --allow-cidr overrides allow matching v4 DNS and v6 NAT64/DNS.
        assert!(policy.check_dns_answer_ip(std_ip!("192.168.99.10")).is_allowed());
        assert!(policy.check_nat64_v6(std_ip_v6!("fd99::1"), 80, Protocol::Tcp).is_allowed());
    }

    #[fuchsia::test]
    fn deny_all_default_action_blocks_unlisted_public_ips() {
        let json = r#"{
            "version": 1,
            "default_action": "deny_all",
            "rules": [
                {
                    "name": "allow_example",
                    "action": "allow",
                    "cidrs": ["93.184.216.0/24", "2606:2800:220:1::/64"],
                    "protocols": ["tcp"],
                    "ports": [443]
                }
            ]
        }"#;
        let policy = EgressPolicy::from_json_str(json).unwrap();
        assert!(
            policy
                .check_nat64_v6(std_ip_v6!("2606:2800:220:1::1"), 443, Protocol::Tcp)
                .is_allowed()
        );
        assert!(
            !policy
                .check_nat64_v6(std_ip_v6!("2606:2800:220:1::1"), 80, Protocol::Tcp)
                .is_allowed()
        );
        assert!(
            !policy
                .check_nat64_v6(std_ip_v6!("2001:4860:4860::8888"), 443, Protocol::Tcp)
                .is_allowed()
        );
        assert!(policy.check_dns_answer_ip(std_ip!("93.184.216.34")).is_allowed());
        assert!(!policy.check_dns_answer_ip(std_ip!("8.8.8.8")).is_allowed());
    }

    #[fuchsia::test]
    fn helper_branches_dns_port_deny_from_file_nat64_overrides_and_zero_prefix() {
        // 1. Port-scoped Deny rule must not block DNS resolution for other ports.
        let port_deny_policy = EgressPolicy::from_json_str(
            r#"{
                "version": 1,
                "default_action": "allow_public_only",
                "rules": [
                    {
                        "name": "deny_port_8080",
                        "action": "deny",
                        "cidrs": ["93.184.216.0/24", "2606:2800:220:1::/64"],
                        "protocols": ["tcp"],
                        "ports": [8080]
                    }
                ]
            }"#,
        )
        .unwrap();
        assert!(port_deny_policy.check_dns_answer_ip(std_ip!("93.184.216.34")).is_allowed());
        assert!(port_deny_policy.check_dns_answer_ip(std_ip!("2606:2800:220:1::1")).is_allowed());
        assert_eq!(
            port_deny_policy.check_nat64_v6(std_ip_v6!("2606:2800:220:1::1"), 8080, Protocol::Tcp),
            EgressDecision::Deny { rule: "deny_port_8080".to_string() }
        );
        assert!(
            port_deny_policy
                .check_nat64_v6(std_ip_v6!("2606:2800:220:1::1"), 443, Protocol::Tcp)
                .is_allowed()
        );

        // 2. EgressPolicy::from_file (valid JSON file and missing file error path).
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            r#"{"version":1,"default_action":"deny_all","rules":[{"name":"allow_dns","action":"allow","cidrs":["8.8.8.8/32"]}]}"#,
        )
        .unwrap();
        let loaded = EgressPolicy::from_file(tmp.path()).unwrap();
        assert!(loaded.check_dns_answer_ip(std_ip!("8.8.8.8")).is_allowed());
        assert!(!loaded.check_dns_answer_ip(std_ip!("1.1.1.1")).is_allowed());

        let missing = tmp.path().with_extension("does-not-exist.json");
        assert!(matches!(EgressPolicy::from_file(&missing), Err(PolicyError::Io { .. })));

        // 3. is_nat64_synthetic_v4 boundaries.
        assert!(is_nat64_synthetic_v4(std_ip_v4!("198.18.0.0")));
        assert!(is_nat64_synthetic_v4(std_ip_v4!("198.19.255.255")));
        assert!(!is_nat64_synthetic_v4(std_ip_v4!("198.17.255.255")));
        assert!(!is_nat64_synthetic_v4(std_ip_v4!("198.20.0.0")));

        // 4. has_cli_overrides.
        let base = EgressPolicy::default_public_only();
        assert!(!base.has_cli_overrides());
        assert!(base.clone().with_allow_host_ports(vec![8080]).has_cli_overrides());
        assert!(
            base.with_allow_cidrs(vec![IpCidr::from(net_subnet_v4!("10.0.0.0/8"))])
                .has_cli_overrides()
        );

        // 5. /0 CIDRs (prefix_len == 0 guard).
        let all_v4 = IpCidr::new_v4(std_ip_v4!("192.0.2.1"), 0);
        assert_eq!(all_v4.to_string(), "0.0.0.0/0");
        assert!(all_v4.contains(std_ip!("0.0.0.0")));
        assert!(all_v4.contains(std_ip!("255.255.255.255")));
        assert!(!all_v4.contains(std_ip!("::1")));

        let all_v6 = IpCidr::new_v6(std_ip_v6!("2001:db8::1"), 0);
        assert_eq!(all_v6.to_string(), "::/0");
        assert!(all_v6.contains(std_ip!("::")));
        assert!(all_v6.contains(std_ip!("ffff::1")));
        assert!(!all_v6.contains(std_ip!("1.2.3.4")));
    }

    #[fuchsia::test]
    fn rejects_invalid_version_unknown_fields_empty_rules_and_bad_cidr() {
        assert!(EgressPolicy::from_json_str(r#"{"version": 2}"#).is_err());
        // Unknown fields must fail closed rather than silently defaulting.
        assert!(
            EgressPolicy::from_json_str(r#"{"version": 1, "defualt_action": "deny_all"}"#).is_err()
        );
        assert!(
            EgressPolicy::from_json_str(
                r#"{"version": 1, "rules": [{"name": "r", "action": "allow", "cidrs": ["8.8.8.8/32"], "port": [443]}]}"#
            )
            .is_err()
        );
        // Empty cidrs, protocols, or ports arrays must be rejected.
        assert!(
            EgressPolicy::from_json_str(
                r#"{"version": 1, "rules": [{"name": "r", "action": "allow", "cidrs": []}]}"#
            )
            .is_err()
        );
        assert!(
            EgressPolicy::from_json_str(
                r#"{"version": 1, "rules": [{"name": "r", "action": "allow", "cidrs": ["8.8.8.8/32"], "protocols": []}]}"#
            )
            .is_err()
        );
        assert!(
            EgressPolicy::from_json_str(
                r#"{"version": 1, "rules": [{"name": "r", "action": "allow", "cidrs": ["8.8.8.8/32"], "ports": []}]}"#
            )
            .is_err()
        );
        // ICMP combined with ports must be rejected.
        assert!(
            EgressPolicy::from_json_str(
                r#"{"version": 1, "rules": [{"name": "r", "action": "allow", "cidrs": ["8.8.8.8/32"], "protocols": ["icmp"], "ports": [80]}]}"#
            )
            .is_err()
        );
        assert!("10.0.0.1/33".parse::<IpCidr>().is_err());
        assert!("2001:db8::/129".parse::<IpCidr>().is_err());
        assert!("not-a-cidr".parse::<IpCidr>().is_err());
    }

    #[fuchsia::test]
    fn dns_check_respects_first_match_ordering_for_port_scoped_allow_before_deny() {
        let json = r#"{
            "version": 1,
            "default_action": "allow_public_only",
            "rules": [
                {
                    "name": "allow_internal_https",
                    "action": "allow",
                    "cidrs": ["10.200.0.0/16"],
                    "protocols": ["tcp"],
                    "ports": [443]
                },
                {
                    "name": "deny_all_ten",
                    "action": "deny",
                    "cidrs": ["10.0.0.0/8"]
                }
            ]
        }"#;
        let policy = EgressPolicy::from_json_str(json).unwrap();
        assert!(policy.check_dns_answer_ip(std_ip!("10.200.1.5")).is_allowed());
        assert_eq!(
            policy.check_dns_answer_ip(std_ip!("10.1.2.3")),
            EgressDecision::Deny { rule: "deny_all_ten".to_string() }
        );
    }

    #[fuchsia::test]
    fn compiled_filter_routines_validate_and_preserve_rule_invariants() {
        let json = r#"{
            "version": 1,
            "default_action": "deny_all",
            "rules": [
                {
                    "name": "allow_https",
                    "action": "allow",
                    "cidrs": ["93.184.216.0/24", "2606:2800:220:1::/64"],
                    "protocols": ["tcp"],
                    "ports": [443]
                }
            ]
        }"#;
        let policy = EgressPolicy::from_json_str(json)
            .unwrap()
            .with_allow_host_ports(vec![8080])
            .with_allow_cidrs(vec![
                IpCidr::from(net_subnet_v4!("10.0.0.0/8")),
                IpCidr::from(net_subnet_v6!("fd00::/8")),
            ]);
        let config = test_compile_config(true);

        let (v4, v6) = policy.compile_netstack3_filter_routines(&config);

        // Routine 1 (firewall) ordering on IPv4:
        // gateway isolation Drop must precede --allow-cidr 10.0.0.0/8 Accept.
        let v4_fw = &v4.ip.ingress.routines[0].rules;
        let gw_v4_subnet = net_subnet_v4!("10.0.2.2/32");
        let allow_ten_subnet = net_subnet_v4!("10.0.0.0/8");
        let gw_drop_idx = v4_fw
            .iter()
            .position(|r| {
                matches!(r.action, Action::Drop)
                    && matches_subnet(&r.matcher.dst_address, gw_v4_subnet)
            })
            .expect("gateway drop rule");
        let allow_ten_idx = v4_fw
            .iter()
            .position(|r| {
                matches!(r.action, Action::Accept)
                    && matches_subnet(&r.matcher.dst_address, allow_ten_subnet)
            })
            .expect("--allow-cidr 10/8 rule");
        assert!(gw_drop_idx < allow_ten_idx);

        // NAT64 198.18.0.0/15 accept rules must be scoped strictly to TCP and UDP.
        let nat64_subnet = NAT64_SYNTHETIC_V4_CIDR.as_v4_subnet().unwrap();
        let nat64_rules: Vec<_> =
            v4_fw.iter().filter(|r| matches_subnet(&r.matcher.dst_address, nat64_subnet)).collect();
        assert_eq!(nat64_rules.len(), 2);
        assert!(nat64_rules.iter().all(|r| {
            matches!(
                r.matcher.transport_protocol.as_ref().map(|t| t.proto),
                Some(Ipv4Proto::Proto(IpProto::Tcp | IpProto::Udp))
            )
        }));

        // DenyAll ends with a catch-all Drop rule.
        assert!(matches!(v4_fw.last().unwrap().action, Action::Drop));
        assert!(v4_fw.last().unwrap().matcher.dst_address.is_none());

        // Routine 2 dispatches UDP/53 and general UDP via TransparentProxy.
        let v4_udp = &v4.ip.ingress.routines[1].rules;
        assert_eq!(v4_udp.len(), 2);
        assert!(matches!(
            v4_udp[0].action,
            Action::TransparentProxy(TransparentProxy::LocalAddrAndPort(_, p)) if p == DNS_PORT_NONZERO
        ));
        assert!(matches!(
            v4_udp[1].action,
            Action::TransparentProxy(TransparentProxy::LocalAddrAndPort(_, p)) if p == config.udp_tproxy_port
        ));

        // NAT ingress redirects TCP/53 and general TCP only (no UDP rules).
        let v4_nat = &v4.nat.ingress.routines[0].rules;
        assert_eq!(v4_nat.len(), 3);
        assert!(v4_nat.iter().all(|r| {
            matches!(
                r.matcher.transport_protocol.as_ref().map(|t| t.proto),
                Some(Ipv4Proto::Proto(IpProto::Tcp))
            )
        }));

        // Routine 1 on IPv6: ::ffff:0:0/96 and ::/96 drops precede --allow-cidr fd00::/8.
        let v6_fw = &v6.ip.ingress.routines[0].rules;
        let mapped_subnet = IPV4_MAPPED_V6_CIDR.as_v6_subnet().unwrap();
        let compat_subnet = IPV4_COMPATIBLE_V6_CIDR.as_v6_subnet().unwrap();
        let allow_fd00_subnet = net_subnet_v6!("fd00::/8");
        let mapped_idx = v6_fw
            .iter()
            .position(|r| {
                matches!(r.action, Action::Drop)
                    && matches_subnet(&r.matcher.dst_address, mapped_subnet)
            })
            .expect("::ffff:0:0/96 drop");
        let compat_idx = v6_fw
            .iter()
            .position(|r| {
                matches!(r.action, Action::Drop)
                    && matches_subnet(&r.matcher.dst_address, compat_subnet)
            })
            .expect("::/96 drop");
        let allow_fd00_idx = v6_fw
            .iter()
            .position(|r| {
                matches!(r.action, Action::Accept)
                    && matches_subnet(&r.matcher.dst_address, allow_fd00_subnet)
            })
            .expect("--allow-cidr fd00::/8");
        assert!(mapped_idx < allow_fd00_idx);
        assert!(compat_idx < allow_fd00_idx);
        assert!(matches!(v6_fw.last().unwrap().action, Action::Drop));

        // Both IPv4 and IPv6 routines must pass netstack3_core filter validation.
        assert_routines_install_cleanly(v4, v6);

        // Default AllowPublicOnly also produces valid IPv4 & IPv6 routines.
        let (pub_v4, pub_v6) = EgressPolicy::default_public_only()
            .compile_netstack3_filter_routines(&test_compile_config(false));
        assert_routines_install_cleanly(pub_v4, pub_v6);
    }

    struct FilterRuntimeHarness {
        bindings_ctx: HostBindingsCtx,
        device: Option<PureIpDeviceId<HostBindingsCtx>>,
        tx_rx: mpsc::Receiver<IpFrame>,
        dns_udp_rx: mpsc::Receiver<ReceivedUdpDatagram>,
        tproxy_udp_rx: mpsc::Receiver<ReceivedUdpDatagram>,
        v4_udp_sockets: Vec<
            netstack3_core::udp::UdpSocketId<
                Ipv4,
                netstack3_core::device::WeakDeviceId<HostBindingsCtx>,
                HostBindingsCtx,
            >,
        >,
        v6_udp_sockets: Vec<
            netstack3_core::udp::UdpSocketId<
                Ipv6,
                netstack3_core::device::WeakDeviceId<HostBindingsCtx>,
                HostBindingsCtx,
            >,
        >,
        v4_tcp_listener: Option<
            netstack3_core::tcp::TcpSocketId<
                Ipv4,
                netstack3_core::device::WeakDeviceId<HostBindingsCtx>,
                HostBindingsCtx,
            >,
        >,
        v6_tcp_listener: Option<
            netstack3_core::tcp::TcpSocketId<
                Ipv6,
                netstack3_core::device::WeakDeviceId<HostBindingsCtx>,
                HostBindingsCtx,
            >,
        >,
        v4_dns_tcp_listener: Option<
            netstack3_core::tcp::TcpSocketId<
                Ipv4,
                netstack3_core::device::WeakDeviceId<HostBindingsCtx>,
                HostBindingsCtx,
            >,
        >,
        v6_dns_tcp_listener: Option<
            netstack3_core::tcp::TcpSocketId<
                Ipv6,
                netstack3_core::device::WeakDeviceId<HostBindingsCtx>,
                HostBindingsCtx,
            >,
        >,
        blocked_egress: Arc<AtomicU64>,
        core_ctx: StackState<HostBindingsCtx>,
    }

    impl FilterRuntimeHarness {
        fn new(policy: &EgressPolicy, allow_nat64_prefix: bool) -> Self {
            let (tx_frames, tx_rx) = mpsc::channel(64);
            let mut bindings_ctx = HostBindingsCtx::new(tx_frames);
            let mut builder = StackStateBuilder::default();
            let _ = builder
                .ipv6_builder()
                .slaac_stable_secret_key(IidSecret::new_random(&mut bindings_ctx.rng()));
            let core_ctx = builder.build_with_ctx(&mut bindings_ctx);

            let device = core_ctx.api(&mut bindings_ctx).device::<PureIpDevice>().add_device(
                HostDeviceId { id: NonZeroU64::new(1).unwrap(), name: "filter-test".to_string() },
                PureIpDeviceCreationProperties {
                    max_mtu: Mtu::new(1500),
                    tx_offload_spec: ChecksumOffloadSpec::none(),
                },
                RawMetric(100),
                HostDeviceState,
                VecBufAllocator,
            );
            let dev_id: DeviceId<HostBindingsCtx> = device.clone().into();
            let _ = core_ctx
                .api(&mut bindings_ctx)
                .device_ip::<Ipv4>()
                .update_configuration(
                    &dev_id,
                    Ipv4DeviceConfigurationUpdate {
                        ip_config: IpDeviceConfigurationUpdate {
                            ip_enabled: Some(true),
                            gmp_enabled: Some(false),
                            dad_transmits: Some(None),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .unwrap();
            let _ = core_ctx
                .api(&mut bindings_ctx)
                .device_ip::<Ipv6>()
                .update_configuration(
                    &dev_id,
                    Ipv6DeviceConfigurationUpdate {
                        max_router_solicitations: Some(None),
                        ip_config: IpDeviceConfigurationUpdate {
                            ip_enabled: Some(true),
                            gmp_enabled: Some(false),
                            dad_transmits: Some(None),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .unwrap();

            let gw_v4 = net_ip_v4!("10.0.2.2");
            let gw_v6 = net_ip_v6!("fd00:f0c5:1a::1");
            core_ctx
                .api(&mut bindings_ctx)
                .device_ip::<Ipv4>()
                .add_ip_addr_subnet(&dev_id, AddrSubnet::new(gw_v4, 24).unwrap())
                .unwrap();
            core_ctx
                .api(&mut bindings_ctx)
                .device_ip::<Ipv6>()
                .add_ip_addr_subnet(&dev_id, AddrSubnet::new(gw_v6, 64).unwrap())
                .unwrap();

            let v4_table = core_ctx.api(&mut bindings_ctx).routes::<Ipv4>().main_table_id();
            core_ctx.api(&mut bindings_ctx).routes::<Ipv4>().set_routes(
                &v4_table,
                vec![
                    Entry {
                        subnet: net_subnet_v4!("0.0.0.0/0"),
                        device: dev_id.clone(),
                        gateway: None,
                        metric: Metric::MetricTracksInterface(RawMetric(100)),
                        route_preference: RoutePreference::Medium,
                    }
                    .with_generation(Generation::initial()),
                ],
            );
            let v6_table = core_ctx.api(&mut bindings_ctx).routes::<Ipv6>().main_table_id();
            core_ctx.api(&mut bindings_ctx).routes::<Ipv6>().set_routes(
                &v6_table,
                vec![
                    Entry {
                        subnet: net_subnet_v6!("::/0"),
                        device: dev_id,
                        gateway: None,
                        metric: Metric::MetricTracksInterface(RawMetric(100)),
                        route_preference: RoutePreference::Medium,
                    }
                    .with_generation(Generation::initial()),
                ],
            );

            let config = test_compile_config(allow_nat64_prefix);
            let blocked_egress = Arc::clone(&config.blocked_egress);
            let (v4_routines, v6_routines) = policy.compile_netstack3_filter_routines(&config);
            core_ctx
                .api(&mut bindings_ctx)
                .filter()
                .set_filter_state(v4_routines, v6_routines)
                .unwrap();

            let (dns_udp_tx, dns_udp_rx) = mpsc::channel(32);
            let (tproxy_udp_tx, tproxy_udp_rx) = mpsc::channel(32);
            let mut v4_udp_sockets = Vec::new();
            let mut v6_udp_sockets = Vec::new();
            for (port, tx) in
                [(DNS_PORT_NONZERO, dns_udp_tx), (config.udp_tproxy_port, tproxy_udp_tx)]
            {
                let v4_sock = core_ctx
                    .api(&mut bindings_ctx)
                    .udp::<Ipv4>()
                    .create_with(UdpSocketExternalData::Receiver(tx.clone()));
                core_ctx.api(&mut bindings_ctx).udp::<Ipv4>().set_transparent(&v4_sock, true);
                core_ctx
                    .api(&mut bindings_ctx)
                    .udp::<Ipv4>()
                    .listen(
                        &v4_sock,
                        Some(ZonedAddr::Unzoned(SpecifiedAddr::new(gw_v4).unwrap())),
                        Some(port),
                    )
                    .unwrap();
                v4_udp_sockets.push(v4_sock);

                let v6_sock = core_ctx
                    .api(&mut bindings_ctx)
                    .udp::<Ipv6>()
                    .create_with(UdpSocketExternalData::Receiver(tx));
                core_ctx
                    .api(&mut bindings_ctx)
                    .udp::<Ipv6>()
                    .set_dual_stack_enabled(&v6_sock, false)
                    .unwrap();
                core_ctx.api(&mut bindings_ctx).udp::<Ipv6>().set_transparent(&v6_sock, true);
                core_ctx
                    .api(&mut bindings_ctx)
                    .udp::<Ipv6>()
                    .listen(
                        &v6_sock,
                        Some(ZonedAddr::Unzoned(SpecifiedAddr::new(gw_v6).unwrap())),
                        Some(port),
                    )
                    .unwrap();
                v6_udp_sockets.push(v6_sock);
            }

            let backlog = NonZeroUsize::new(16).unwrap();
            let make_v4_listener =
                |core: &StackState<HostBindingsCtx>, bc: &mut HostBindingsCtx, port: NonZeroU16| {
                    let s = core
                        .api(&mut *bc)
                        .tcp::<Ipv4>()
                        .create(HostTcpSocketConfig::listener(Arc::new(Notify::new())));
                    core.api(&mut *bc)
                        .tcp::<Ipv4>()
                        .bind(
                            &s,
                            Some(ZonedAddr::Unzoned(SpecifiedAddr::new(gw_v4).unwrap())),
                            Some(port),
                        )
                        .unwrap();
                    core.api(bc).tcp::<Ipv4>().listen(&s, backlog).unwrap();
                    s
                };
            let make_v6_listener =
                |core: &StackState<HostBindingsCtx>, bc: &mut HostBindingsCtx, port: NonZeroU16| {
                    let s = core
                        .api(&mut *bc)
                        .tcp::<Ipv6>()
                        .create(HostTcpSocketConfig::listener(Arc::new(Notify::new())));
                    core.api(&mut *bc).tcp::<Ipv6>().set_dual_stack_enabled(&s, false).unwrap();
                    core.api(&mut *bc)
                        .tcp::<Ipv6>()
                        .bind(
                            &s,
                            Some(ZonedAddr::Unzoned(SpecifiedAddr::new(gw_v6).unwrap())),
                            Some(port),
                        )
                        .unwrap();
                    core.api(bc).tcp::<Ipv6>().listen(&s, backlog).unwrap();
                    s
                };

            let v4_tcp_listener =
                make_v4_listener(&core_ctx, &mut bindings_ctx, config.tcp_proxy_port);
            let v6_tcp_listener =
                make_v6_listener(&core_ctx, &mut bindings_ctx, config.tcp_proxy_port);
            let v4_dns_tcp_listener =
                make_v4_listener(&core_ctx, &mut bindings_ctx, DNS_PORT_NONZERO);
            let v6_dns_tcp_listener =
                make_v6_listener(&core_ctx, &mut bindings_ctx, DNS_PORT_NONZERO);

            Self {
                bindings_ctx,
                device: Some(device),
                tx_rx,
                dns_udp_rx,
                tproxy_udp_rx,
                v4_udp_sockets,
                v6_udp_sockets,
                v4_tcp_listener: Some(v4_tcp_listener),
                v6_tcp_listener: Some(v6_tcp_listener),
                v4_dns_tcp_listener: Some(v4_dns_tcp_listener),
                v6_dns_tcp_listener: Some(v6_dns_tcp_listener),
                blocked_egress,
                core_ctx,
            }
        }

        fn blocked_count(&self) -> u64 {
            self.blocked_egress.load(Ordering::Relaxed)
        }

        fn inject_v4(&mut self, bytes: Vec<u8>) {
            let device_id = self.device.as_ref().unwrap().clone();
            self.core_ctx.api(&mut self.bindings_ctx).device::<PureIpDevice>().receive_frame(
                PureIpDeviceReceiveFrameMetadata {
                    device_id,
                    ip_version: NetIpVersion::V4,
                    parsing_context: NetworkParsingContext::default(),
                    gso_info: None,
                },
                Buf::new(bytes, ..),
            );
        }

        fn inject_v6(&mut self, bytes: Vec<u8>) {
            let device_id = self.device.as_ref().unwrap().clone();
            self.core_ctx.api(&mut self.bindings_ctx).device::<PureIpDevice>().receive_frame(
                PureIpDeviceReceiveFrameMetadata {
                    device_id,
                    ip_version: NetIpVersion::V6,
                    parsing_context: NetworkParsingContext::default(),
                    gso_info: None,
                },
                Buf::new(bytes, ..),
            );
        }

        fn complete_v4_tcp_handshake(
            &mut self,
            src: NetIpv4Addr,
            src_port: u16,
            dst: NetIpv4Addr,
            dst_port: u16,
        ) {
            while self.tx_rx.try_recv().is_ok() {}
            let mut syn = TcpSegmentBuilder::new(
                src,
                dst,
                NonZeroU16::new(src_port).unwrap(),
                NonZeroU16::new(dst_port).unwrap(),
                1000,
                None,
                65535,
            );
            syn.syn(true);
            let syn_bytes = Buf::new(Vec::new(), ..)
                .wrap_in(syn)
                .wrap_in(Ipv4PacketBuilder::new(src, dst, 64, Ipv4Proto::Proto(IpProto::Tcp)))
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .unwrap()
                .unwrap_b()
                .into_inner();
            self.inject_v4(syn_bytes);

            let reply = self.tx_rx.try_recv().expect("expected TCP SYN-ACK for allowed v4 flow");
            let mut slice = reply.bytes.as_slice();
            let ip_pkt = slice.parse::<Ipv4Packet<_>>().unwrap();
            assert_eq!(ip_pkt.src_ip(), dst);
            let mut body = ip_pkt.body();
            let tcp = body
                .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(ip_pkt.src_ip(), ip_pkt.dst_ip()))
                .unwrap();
            assert!(tcp.syn() && tcp.ack_num().is_some());

            let ack = TcpSegmentBuilder::new(
                src,
                dst,
                NonZeroU16::new(src_port).unwrap(),
                NonZeroU16::new(dst_port).unwrap(),
                1001,
                Some(tcp.seq_num().wrapping_add(1)),
                65535,
            );
            let ack_bytes = Buf::new(Vec::new(), ..)
                .wrap_in(ack)
                .wrap_in(Ipv4PacketBuilder::new(src, dst, 64, Ipv4Proto::Proto(IpProto::Tcp)))
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .unwrap()
                .unwrap_b()
                .into_inner();
            self.inject_v4(ack_bytes);
        }

        fn complete_v6_tcp_handshake(
            &mut self,
            src: NetIpv6Addr,
            src_port: u16,
            dst: NetIpv6Addr,
            dst_port: u16,
        ) {
            while self.tx_rx.try_recv().is_ok() {}
            let mut syn = TcpSegmentBuilder::new(
                src,
                dst,
                NonZeroU16::new(src_port).unwrap(),
                NonZeroU16::new(dst_port).unwrap(),
                2000,
                None,
                65535,
            );
            syn.syn(true);
            let syn_bytes = Buf::new(Vec::new(), ..)
                .wrap_in(syn)
                .wrap_in(Ipv6PacketBuilder::new(src, dst, 64, Ipv6Proto::Proto(IpProto::Tcp)))
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .unwrap()
                .unwrap_b()
                .into_inner();
            self.inject_v6(syn_bytes);

            let reply = self.tx_rx.try_recv().expect("expected TCP SYN-ACK for allowed v6 flow");
            let mut slice = reply.bytes.as_slice();
            let ip_pkt = slice.parse::<Ipv6Packet<_>>().unwrap();
            assert_eq!(ip_pkt.src_ip(), dst);
            let mut body = ip_pkt.body();
            let tcp = body
                .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(ip_pkt.src_ip(), ip_pkt.dst_ip()))
                .unwrap();
            assert!(tcp.syn() && tcp.ack_num().is_some());

            let ack = TcpSegmentBuilder::new(
                src,
                dst,
                NonZeroU16::new(src_port).unwrap(),
                NonZeroU16::new(dst_port).unwrap(),
                2001,
                Some(tcp.seq_num().wrapping_add(1)),
                65535,
            );
            let ack_bytes = Buf::new(Vec::new(), ..)
                .wrap_in(ack)
                .wrap_in(Ipv6PacketBuilder::new(src, dst, 64, Ipv6Proto::Proto(IpProto::Tcp)))
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .unwrap()
                .unwrap_b()
                .into_inner();
            self.inject_v6(ack_bytes);
        }
    }

    impl Drop for FilterRuntimeHarness {
        fn drop(&mut self) {
            if let Some(id) = self.v4_tcp_listener.take() {
                self.core_ctx.api(&mut self.bindings_ctx).tcp::<Ipv4>().close(id);
            }
            if let Some(id) = self.v6_tcp_listener.take() {
                self.core_ctx.api(&mut self.bindings_ctx).tcp::<Ipv6>().close(id);
            }
            if let Some(id) = self.v4_dns_tcp_listener.take() {
                self.core_ctx.api(&mut self.bindings_ctx).tcp::<Ipv4>().close(id);
            }
            if let Some(id) = self.v6_dns_tcp_listener.take() {
                self.core_ctx.api(&mut self.bindings_ctx).tcp::<Ipv6>().close(id);
            }
            for id in self.v4_udp_sockets.drain(..) {
                let _ = self.core_ctx.api(&mut self.bindings_ctx).udp::<Ipv4>().close(id);
            }
            for id in self.v6_udp_sockets.drain(..) {
                let _ = self.core_ctx.api(&mut self.bindings_ctx).udp::<Ipv6>().close(id);
            }
            let v4_table =
                self.core_ctx.api(&mut self.bindings_ctx).routes::<Ipv4>().main_table_id();
            self.core_ctx
                .api(&mut self.bindings_ctx)
                .routes::<Ipv4>()
                .set_routes(&v4_table, Vec::new());
            let v6_table =
                self.core_ctx.api(&mut self.bindings_ctx).routes::<Ipv6>().main_table_id();
            self.core_ctx
                .api(&mut self.bindings_ctx)
                .routes::<Ipv6>()
                .set_routes(&v6_table, Vec::new());
            self.bindings_ctx.timer_wheel().clear();
            if let Some(dev) = self.device.take() {
                let _ = self
                    .core_ctx
                    .api(&mut self.bindings_ctx)
                    .device::<PureIpDevice>()
                    .remove_device(dev);
            }
        }
    }

    fn make_v4_udp(
        src: NetIpv4Addr,
        src_port: u16,
        dst: NetIpv4Addr,
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        Buf::new(payload.to_vec(), ..)
            .wrap_in(UdpPacketBuilder::new(
                src,
                dst,
                NonZeroU16::new(src_port),
                NonZeroU16::new(dst_port).unwrap(),
            ))
            .wrap_in(Ipv4PacketBuilder::new(src, dst, 64, Ipv4Proto::Proto(IpProto::Udp)))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b()
            .into_inner()
    }

    fn make_v6_udp(
        src: NetIpv6Addr,
        src_port: u16,
        dst: NetIpv6Addr,
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        Buf::new(payload.to_vec(), ..)
            .wrap_in(UdpPacketBuilder::new(
                src,
                dst,
                NonZeroU16::new(src_port),
                NonZeroU16::new(dst_port).unwrap(),
            ))
            .wrap_in(Ipv6PacketBuilder::new(src, dst, 64, Ipv6Proto::Proto(IpProto::Udp)))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b()
            .into_inner()
    }

    fn make_v4_icmp_echo(src: NetIpv4Addr, dst: NetIpv4Addr, id: u16, seq: u16) -> Vec<u8> {
        Buf::new(b"ping".to_vec(), ..)
            .wrap_in(IcmpPacketBuilder::<Ipv4, _>::new(
                src,
                dst,
                IcmpZeroCode,
                IcmpEchoRequest::new(id, seq),
            ))
            .wrap_in(Ipv4PacketBuilder::new(src, dst, 64, Ipv4Proto::Icmp))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b()
            .into_inner()
    }

    fn make_v6_icmp_echo(src: NetIpv6Addr, dst: NetIpv6Addr, id: u16, seq: u16) -> Vec<u8> {
        Buf::new(b"ping6".to_vec(), ..)
            .wrap_in(IcmpPacketBuilder::<Ipv6, _>::new(
                src,
                dst,
                IcmpZeroCode,
                IcmpEchoRequest::new(id, seq),
            ))
            .wrap_in(Ipv6PacketBuilder::new(src, dst, 64, Ipv6Proto::Icmpv6))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b()
            .into_inner()
    }

    #[fuchsia::test]
    fn compiled_filter_routines_runtime_enforcement_and_dispatch() {
        // Policy with `--allow-cidr 10.0.0.0/8` and `--allow-cidr fd00::/8` to
        // prove gateway isolation and IPv6 non-routable drops still precede CLI
        // allow overrides, plus NAT64 enabled for 198.18.0.0/15 TCP/UDP only.
        let policy = EgressPolicy::default_public_only()
            .with_allow_host_ports(vec![8080])
            .with_allow_cidrs(vec![
                IpCidr::from(net_subnet_v4!("10.0.0.0/8")),
                IpCidr::from(net_subnet_v6!("fd00::/8")),
            ]);
        let mut h = FilterRuntimeHarness::new(&policy, true);
        let guest_v4 = net_ip_v4!("10.0.2.15");
        let gw_v4 = net_ip_v4!("10.0.2.2");
        let guest_v6 = net_ip_v6!("fd00:f0c5:1a::2");
        let gw_v6 = net_ip_v6!("fd00:f0c5:1a::1");

        // 1. Gateway isolation: unlisted gateway port 8081 is dropped & counted
        //    even though --allow-cidr 10.0.0.0/8 is active; allowed :8080 passes.
        h.inject_v4(make_v4_udp(guest_v4, 40001, gw_v4, 8081, b"blocked-gw"));
        assert!(h.tproxy_udp_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 1);

        h.inject_v4(make_v4_udp(guest_v4, 40002, gw_v4, 8080, b"allowed-gw"));
        let dgram = h.tproxy_udp_rx.try_recv().expect("allowed gateway port reaches TPROXY");
        assert_eq!(dgram.orig_dst, std_socket_addr!("10.0.2.2:8080"));
        assert_eq!(h.blocked_count(), 1);

        // Native gateway ICMPv4 and ICMPv6 echo accepted without bumping blocked_egress.
        h.inject_v4(make_v4_icmp_echo(guest_v4, gw_v4, 1, 1));
        let icmp4_reply = h.tx_rx.try_recv().expect("gateway ICMPv4 echo reply");
        let mut s = icmp4_reply.bytes.as_slice();
        let ip4 = s.parse::<Ipv4Packet<_>>().unwrap();
        assert_eq!(ip4.proto(), Ipv4Proto::Icmp);
        assert_eq!(ip4.body()[0], u8::from(Icmpv4MessageType::EchoReply));
        assert_eq!(h.blocked_count(), 1);

        h.inject_v6(make_v6_icmp_echo(guest_v6, gw_v6, 2, 1));
        let icmp6_reply = h.tx_rx.try_recv().expect("gateway ICMPv6 echo reply");
        let mut s6 = icmp6_reply.bytes.as_slice();
        let ip6 = s6.parse::<Ipv6Packet<_>>().unwrap();
        assert_eq!(ip6.body()[0], u8::from(Icmpv6MessageType::EchoReply));
        assert_eq!(h.blocked_count(), 1);

        // 2. NAT64 198.18.0.0/15: UDP accepted into TPROXY, ICMP dropped & counted.
        h.inject_v4(make_v4_udp(guest_v4, 40003, net_ip_v4!("198.18.0.5"), 443, b"nat64-ok"));
        let nat64_dgram = h.tproxy_udp_rx.try_recv().expect("NAT64 UDP accepted");
        assert_eq!(nat64_dgram.orig_dst, std_socket_addr!("198.18.0.5:443"));
        assert_eq!(h.blocked_count(), 1);

        h.inject_v4(make_v4_icmp_echo(guest_v4, net_ip_v4!("198.18.0.5"), 3, 1));
        assert!(h.tx_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 2);

        // 3. Routine 1 -> Routine 2 UDP TransparentProxy dispatch (DNS :53 vs general UDP).
        h.inject_v4(make_v4_udp(guest_v4, 40004, net_ip_v4!("8.8.8.8"), 53, b"dns-q"));
        let dns_dgram = h.dns_udp_rx.try_recv().expect("external UDP/53 dispatched to DNS socket");
        assert_eq!(dns_dgram.orig_dst, std_socket_addr!("8.8.8.8:53"));
        assert!(h.tproxy_udp_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 2);

        h.inject_v4(make_v4_udp(guest_v4, 40005, net_ip_v4!("93.184.216.34"), 443, b"quic"));
        let udp_dgram = h.tproxy_udp_rx.try_recv().expect("public UDP dispatched to TPROXY socket");
        assert_eq!(udp_dgram.orig_dst, std_socket_addr!("93.184.216.34:443"));
        assert!(h.dns_udp_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 2);

        // Blocked private IPv4 and IPv4-mapped/compatible IPv6 dropped & counted.
        h.inject_v4(make_v4_udp(guest_v4, 40006, net_ip_v4!("192.168.1.1"), 443, b"priv"));
        assert!(h.tproxy_udp_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 3);

        h.inject_v6(make_v6_udp(guest_v6, 40007, net_ip_v6!("::ffff:127.0.0.1"), 443, b"mapped"));
        assert!(h.tproxy_udp_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 4);

        h.inject_v6(make_v6_udp(guest_v6, 40008, net_ip_v6!("::127.0.0.1"), 443, b"compat"));
        assert!(h.tproxy_udp_rx.try_recv().is_err());
        assert_eq!(h.blocked_count(), 5);

        // 4. NatRoutines::ingress TCP Redirect vs direct gateway TCP/53 Accept (IPv4 & IPv6).
        h.complete_v4_tcp_handshake(guest_v4, 41001, net_ip_v4!("93.184.216.34"), 443);
        let (conn_v4, _, _) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv4>()
            .accept(h.v4_tcp_listener.as_ref().unwrap())
            .unwrap();
        let (orig_ip, orig_port) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv4>()
            .get_original_destination(&conn_v4)
            .unwrap();
        assert_eq!(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from(orig_ip.get())), orig_port.get()),
            std_socket_addr!("93.184.216.34:443")
        );
        h.core_ctx.api(&mut h.bindings_ctx).tcp::<Ipv4>().close(conn_v4);

        // External TCP/53 is redirected to the :53 DNS listener with original destination.
        h.complete_v4_tcp_handshake(guest_v4, 41002, net_ip_v4!("8.8.8.8"), 53);
        let (ext_dns_v4, _, _) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv4>()
            .accept(h.v4_dns_tcp_listener.as_ref().unwrap())
            .unwrap();
        let (orig_dns_ip, orig_dns_port) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv4>()
            .get_original_destination(&ext_dns_v4)
            .unwrap();
        assert_eq!(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from(orig_dns_ip.get())), orig_dns_port.get()),
            std_socket_addr!("8.8.8.8:53")
        );
        h.core_ctx.api(&mut h.bindings_ctx).tcp::<Ipv4>().close(ext_dns_v4);

        // Direct gateway TCP/53 hits Action::Accept (not NAT-redirected) and lands on :53 listener.
        h.complete_v4_tcp_handshake(guest_v4, 41003, gw_v4, 53);
        let (direct_dns_v4, _, _) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv4>()
            .accept(h.v4_dns_tcp_listener.as_ref().unwrap())
            .unwrap();
        assert!(matches!(
            h.core_ctx
                .api(&mut h.bindings_ctx)
                .tcp::<Ipv4>()
                .get_original_destination(&direct_dns_v4),
            Err(OriginalDestinationError::NotFound)
        ));
        h.core_ctx.api(&mut h.bindings_ctx).tcp::<Ipv4>().close(direct_dns_v4);

        // IPv6 TCP Redirect & direct gateway TCP/53 Accept.
        h.complete_v6_tcp_handshake(guest_v6, 41004, net_ip_v6!("2606:2800:220:1::1"), 443);
        let (conn_v6, _, _) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv6>()
            .accept(h.v6_tcp_listener.as_ref().unwrap())
            .unwrap();
        let (orig_v6, orig_v6_port) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv6>()
            .get_original_destination(&conn_v6)
            .unwrap();
        assert_eq!(
            SocketAddr::new(IpAddr::V6(Ipv6Addr::from(orig_v6.get())), orig_v6_port.get()),
            std_socket_addr!("[2606:2800:220:1::1]:443")
        );
        h.core_ctx.api(&mut h.bindings_ctx).tcp::<Ipv6>().close(conn_v6);

        h.complete_v6_tcp_handshake(guest_v6, 41005, gw_v6, 53);
        let (direct_dns_v6, _, _) = h
            .core_ctx
            .api(&mut h.bindings_ctx)
            .tcp::<Ipv6>()
            .accept(h.v6_dns_tcp_listener.as_ref().unwrap())
            .unwrap();
        assert!(matches!(
            h.core_ctx
                .api(&mut h.bindings_ctx)
                .tcp::<Ipv6>()
                .get_original_destination(&direct_dns_v6),
            Err(OriginalDestinationError::NotFound)
        ));
        h.core_ctx.api(&mut h.bindings_ctx).tcp::<Ipv6>().close(direct_dns_v6);

        // Accepted TCP/UDP/ICMP traffic never incremented blocked_egress.
        assert_eq!(h.blocked_count(), 5);
    }

    #[fuchsia::test]
    #[should_panic(expected = "IPv4 prefix length must be <= 32")]
    fn cidr_new_v4_panics_on_overflow_prefix() {
        let _ = IpCidr::new_v4(Ipv4Addr::LOCALHOST, 33);
    }

    #[fuchsia::test]
    #[should_panic(expected = "IPv6 prefix length must be <= 128")]
    fn cidr_new_v6_panics_on_overflow_prefix() {
        let _ = IpCidr::new_v6(Ipv6Addr::LOCALHOST, 129);
    }
}
