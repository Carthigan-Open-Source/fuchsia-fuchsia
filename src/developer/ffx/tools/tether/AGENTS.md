# `ffx tether` Architecture and Developer Guide

This document describes the architecture, theory of operation, and module layout
of `//src/developer/ffx/tools/tether` for contributors and AI agents. For CLI
usage, configuration flags, and machine output contracts, see
[README.md](README.md).

## Motivation and Design Goals

Fuchsia targets connected over non-IP transports (such as USB-VSOCK or UART) or
hosted in unprivileged development environments lack outbound internet
connectivity. `ffx tether` bridges a pure-IP L3 virtual interface on the target
over FDomain into an unmodified, host-embedded `netstack3-core` instance.

Core design constraints:

* **Zero `netstack3-core` modifications:** Reuse unmodified `netstack3-core`
  `PureIpDevice`, `netstack3_filter`, NAT `Action::Redirect`,
  `TcpApi::get_original_destination()`, and UDP `Action::TransparentProxy`.
* **Zero custom packet parsing or synthesis:** Every L3 frame flows directly
  between target `fuchsia.net.tun` and host `netstack3-core`.
* **Unprivileged host execution:** Forward outbound target traffic via ordinary
  host TCP and UDP sockets (`tokio::net`).
* **Zero target OS changes:** Provision target networking purely via existing
  FIDL protocols routed through Remote Control Service (RCS) over FDomain.
* **Host-enforced egress isolation:** Treat the target device as an untrusted
  L3 peer and enforce all firewall and DNS filtering on the host.
* **Channel-bound lifecycle:** Tie target interface and route lifetimes to
  FDomain channels so abrupt disconnects clean up automatically, and mirror
  `ffx forward`'s `RetryConnector` + `VerifiedMachineWriter` contract.

## Architecture

```text
+--------------------------------------+       +-------------------------------------------------+
| Target Device (Fuchsia / Starnix)    |       | Host Process (ffx tether, unprivileged)         |
|                                      |       |                                                 |
|  Apps & System Services              |       |  TunFidlTransport (pipelined RX/TX)             |
|            |                         |       |                      |                          |
|            v                         |       |                      v                          |
|  Target Netstack3 (L3 TUN iface)     |       |  Host netstack3-core (PureIpDevice)             |
|            |                         |       |    |-- IpRoutines::ingress (Egress Firewall)    |
|            v                         |       |    |-- IpRoutines::ingress (UDP TPROXY)         |
|  /core/network-tun (fuchsia.net.tun) |       |    `-- NatRoutines::ingress (TCP Redirect)      |
|            |                         |       |            |              |              |      |
|            v                         |       |            v              v              v      |
|  RCS / FDomain Server <===== FDomain Link ====>     DNS Proxy      TCP Proxy      UDP Proxy    |
+--------------------------------------+       |     (UDP/TCP :53) (Redirect :15001) (TPROXY)    |
                                               |            \              |              /      |
                                               +-------------\-------------|-------------/-------+
                                                              v            v            v
                                                            Public Internet (IPv4 / IPv6)
```

### Target-Side Provisioning

`target_setup.rs` provisions an unprivileged virtual L3 interface on the target
over FDomain/RCS:

* Creates a blocking pure-IP (IPv4 + IPv6) virtual TUN interface whose name is
  configurable via `--interface-name` (defaulting to `fnptun0`), avoiding
  Ethernet framing, ARP, and NDP.
* Assigns virtual subnet addresses (`10.0.2.15/24` and/or `fd00:f0c5:1a::2/64`)
  and installs channel-bound subnet and default routes (`0.0.0.0/0` and/or
  `::/0`) matching the host's routable address families.
* Best-effort saves existing target DNS servers, points target DNS at the
  virtual gateway (`10.0.2.2:53` and/or `[fd00:f0c5:1a::1]:53`), and restores
  saved servers on graceful teardown.
* Optionally preempts online `fnp*` interfaces that lack a default route (without
  touching the active `ffx` transport interface) and restores them on graceful
  teardown.

Because the TUN device, interface control, and route sets are bound to their
FDomain channels, abrupt disconnects, cable unplugs, or `SIGKILL` tear down the
target interface and routes automatically.

### Pipelined `FrameTransport`

Host `netstack3-core` exchanges raw L3 frames behind the async `FrameTransport`
trait (`transport.rs`). `TunFidlTransport` pipelines concurrent `ReadFrame`
(preserving FIFO frame order) and `WriteFrame` RPCs up to
`fuchsia.net.tun::MAX_PENDING_OPERATIONS` to hide FDomain transport round-trip
latency, with bounded internal channels for host backpressure.

### Host Pure-`netstack3-core` Pipeline

Outbound target packets enter host `netstack3-core`'s `PureIpDevice` (with
virtual gateway addresses `10.0.2.2/24` and `fd00:f0c5:1a::1/64` and on-link
routes back to the target). Filtering, NAT, reassembly, TCP state machines, and
gateway ICMP echo all run natively inside `netstack3-core`.

#### `netstack3_filter` Rule Pipeline

For both IPv4 and IPv6, `EgressPolicy::compile_netstack3_filter_routines`
installs three ordered routines (`IpRoutines::ingress` is split into two
routines so an `Action::Accept` in Routine 1 proceeds to UDP TPROXY in Routine
2):

| Stage & Hook | Match | Action | Purpose |
| :--- | :--- | :--- | :--- |
| **1. `IpRoutines::ingress` (Firewall)** | `dst == gateway` and (ICMP echo, `:53`, or `--allow-host-port`) | `Action::Accept` | Allow gateway DNS, native gateway ping, and explicit host loopback port opt-ins |
| **1. `IpRoutines::ingress` (Firewall)** | Any other `dst == gateway` | `Action::Drop` | Prevent broad allow rules from reaching host loopback or internal proxy listeners |
| **1. `IpRoutines::ingress` (Firewall)** | IPv6 `::ffff:0:0/96` or `::/96` (on IPv6); TCP/UDP to `198.18.0.0/15` when NAT64 is active (on IPv4) | `Action::Drop` / `Action::Accept` | Drop non-routable IPv6 forms before NAT/TPROXY; admit synthetic NAT64 frames for proxy-side IPv6 policy checks |
| **1. `IpRoutines::ingress` (Firewall)** | `--allow-cidr`, ordered policy `rules[]`, then `default_action` | `Action::Accept` / `Action::Drop` | Enforce egress policy before any NAT, conntrack, or TPROXY state is allocated |
| **2. `IpRoutines::ingress` (UDP TPROXY)** | `UDP` `dst_port == 53` | `Action::TransparentProxy(gateway:53)` | Deliver allowed UDP DNS to the host DNS proxy with original destination preserved |
| **2. `IpRoutines::ingress` (UDP TPROXY)** | `UDP` `dst_port != 53` | `Action::TransparentProxy(gateway:15002)` | Deliver allowed non-DNS UDP to the transparent UDP proxy |
| **3. `NatRoutines::ingress` (TCP Redirect)** | `TCP` `dst_port == 53` (`dst != gateway`) | `Action::Redirect(port 53)` | Redirect external TCP DNS queries to the gateway DNS proxy |
| **3. `NatRoutines::ingress` (TCP Redirect)** | `TCP` `dst_port != 53` | `Action::Redirect(port 15001)` | DNAT allowed TCP connections to the local proxy listener; conntrack preserves pre-NAT destination |

#### Proxy Loops

* **TCP Proxy (`tcp_proxy.rs`):** Accepts redirected connections on dual-stack
  listeners at port `15001`, recovers the pre-NAT destination via
  `TcpApi::get_original_destination()`, maps gateway `--allow-host-port`
  destinations to host loopback or NAT64 synthetic addresses to real IPv6, and
  splices bytes to a host `tokio::net::TcpStream` across bounded ring buffers
  with TCP window backpressure.
* **UDP Proxy (`udp_proxy.rs`):** Receives transparently proxied datagrams on
  port `15002` with `UdpPacketMeta` carrying `(src_ip, src_port, orig_dst_ip,
  orig_dst_port)`, maintains a bounded 5-tuple NAT session table mapped to host
  `tokio::net::UdpSocket`s, and transmits replies via cached `IP_TRANSPARENT`
  reply sockets bound to `orig_dst`.
* **DNS Proxy (`dns_proxy.rs`):** Serves UDP/53 and TCP/53 using
  `hickory-proto`, forwarding to `--dns-upstream` or `/etc/resolv.conf` (with
  TCP fallback on truncation and host OS resolver fallback). Filters every
  resolved `A`/`AAAA` record against `EgressPolicy` (returning `REFUSED` if all
  answers are blocked) and optionally synthesizes RFC 2544 `198.18.0.0/15`
  NAT64 `A` records on IPv6-only hosts.
* **Gateway ICMP Echo:** ICMPv4 and ICMPv6 Echo Requests to the virtual gateway
  are answered natively by `netstack3-core`. Proxying external ICMP echo is out
  of scope in v1.

### Egress Policy Enforcement Boundaries

Policy enforcement intentionally avoids duplicating firewall evaluation:

1. **Layer 1 (`netstack3_filter` ingress):** Authoritative for all direct IPv4,
   direct IPv6, and `--allow-host-port` gateway traffic. Drops disallowed
   packets before NAT, conntrack, or proxy allocation and increments
   `blocked_egress`.
   * Explicit drops for IPv4-mapped (`::ffff:0:0/96`) and deprecated
     IPv4-compatible (`::/96`) IPv6 destinations are required in Layer 1:
     `netstack3-core` rejects IPv4-mapped source addresses at IP receive and
     IPv4-mapped destinations at TCP/UDP demux, but `NatRoutines::ingress`
     `Action::Redirect` and UDP `TransparentProxy` rewrite the demux target to
     the gateway before socket demux runs, and `netstack3-core` does not reject
     deprecated `::/96` addresses.
2. **Layer 2 (DNS proxy and NAT64 proxy translation):** Enforces policy where
   Layer 1 cannot inspect the real destination:
   * `dns_proxy.rs` validates upstream `A`/`AAAA` records (including
     `::ffff:0:0/96` and `::/96`, which arrive from the host resolver rather
     than the target wire) via `EgressPolicy::check_dns_answer_ip`.
   * When NAT64 is enabled, Layer 1 only observes the synthetic `198.18.0.0/15`
     IPv4 address. `tcp_proxy.rs` and `udp_proxy.rs` drop unmapped synthetic
     addresses and call `EgressPolicy::check_nat64_v6` on the mapped real IPv6
     address, port, and protocol so port/protocol-scoped IPv6 rules are enforced.
   * Direct IPv4, direct IPv6, and `--allow-host-port` flows are not re-checked
     in the proxies.

### Dual-Stack Selection

Because the target's IPv6 address uses an RFC 4193 ULA (`fd00:f0c5:1a::2/64`),
RFC 6724 address selection prefers IPv4 by default for dual-stack destinations
while explicit IPv6 sockets and IPv6-only destinations route natively over IPv6.

### Resource Limits

Hard host-side caps bound memory and file descriptors against misbehaving
targets:

* Bounded concurrent TCP sessions (`MAX_TCP_SESSIONS`), connect timeout, and
  per-socket ring buffers (`TCP_BUFFER_SIZE`).
* Bounded concurrent UDP NAT sessions (`MAX_UDP_SESSIONS`) with periodic idle
  eviction (`UDP_SESSION_IDLE_TIMEOUT`).
* Bounded concurrent in-flight DNS queries and open guest TCP/53 connections
  with upstream and idle timeouts.

## Directory Structure

* **BUILD.bazel / BUILD.gn**: Bazel and generated GN targets for the library,
  `ffx-tether` binary, and hermetic host tests.
* **README.md**: User guide (CLI options, policy JSON, machine output contract).
* **AGENTS.md**: This architecture and developer guide.
* **src/main.rs**: `fho::execute_tool!` entrypoint for `ffx-tether`.
* **src/lib.rs**: `TetherEngine`, `RetryConnector` session lifecycle loop,
  `VerifiedMachineWriter<TetherMessage>`, host-egress probing, and back-to-back
  `netstack3-core` E2E tests.
* **src/args.rs**: `argh` CLI argument definitions and validation.
* **src/transport.rs**: `FrameTransport` trait and pipelined `TunFidlTransport`
  over FDomain `fuchsia.net.tun`.
* **src/target_setup.rs**: Target TUN creation, interface/address/route
  provisioning, `LookupAdmin` save/restore, and unrouted `fnp*` preemption.
* **src/egress_policy.rs**: `IpCidr`, JSON policy loader, DNS/NAT64 checks, and
  `netstack3_filter` routine compiler.
* **src/host_netstack/mod.rs**: `HostNetstack` facade over unmodified
  `netstack3-core` (`PureIpDevice`, routes, filters, TCP/UDP sockets).
* **src/host_netstack/bindings.rs**: Host `BindingsContext` implementation
  (Tokio timer wheel, TCP ring buffers, UDP receive channels, OS RNG).
* **src/dns_proxy.rs**: Policy-enforcing UDP/TCP DNS proxy (`hickory-proto`) and
  RFC 2544 `Nat64Mapper`.
* **src/tcp_proxy.rs**: DNAT-redirected TCP proxy using
  `TcpApi::get_original_destination()` and bidirectional host stream splicing.
* **src/udp_proxy.rs**: Transparent UDP proxy using `UdpPacketMeta` and cached
  `IP_TRANSPARENT` reply sockets.

## Embedding Notes for Contributors

* Both `src/lib.rs` and `src/main.rs` require `#![recursion_limit = "512"]` for
  `netstack3-core` lock-ordering trait resolution.
* `StackStateBuilder::ipv6_builder().slaac_stable_secret_key(...)` must be set
  before `build_with_ctx` or `netstack3-core` panics at runtime.
* `PureIpDevice` on Netstack3 requires both `FrameType::Ipv4` and
  `FrameType::Ipv6` in port `rx_types` and `tx_types`.
* Follow `//src/developer/ffx/AGENTS.md` (no `anyhow`, `#[fuchsia::test]`,
  `#[cfg(test)]` confined to `mod tests`, FDomain proxies only).
