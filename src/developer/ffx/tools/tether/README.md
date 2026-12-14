# ffx tether

`ffx tether` provides unprivileged, dual-stack (IPv4 and IPv6) reverse-tethered
internet access to a Fuchsia target over any FDomain transport (such as
USB-VSOCK, UART, or forwarded bridges) with no `sudo`, no host kernel TUN/TAP
devices, and no target OS modifications.

For internal architecture, protocol invariants, and contributor guidance, see
[AGENTS.md](AGENTS.md).

## Usage

```bash
# Start reverse tethering with automatic IPv4/IPv6 probing and reconnects:
ffx tether

# Machine-readable NDJSON mode for automated test harnesses (exits on disconnect):
ffx --machine json tether --once

# Use a custom target interface name and larger MTU, and expose host port 8080:
ffx tether --interface-name tether0 --mtu 4096 --allow-host-port 8080
```

### CLI Options

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--interface-name <name>` | `fnptun0` | Target Netstack3 interface name |
| `--ip-version <mode>` | `auto` | `auto` (probe host), `dual`, `v4`, or `v6` |
| `--mtu <bytes>` | `1500` | Virtual L3 TUN MTU (`1280`..=`16384`) |
| `--egress-policy <path>` | `ffx config` `tether.egress_policy` | Path to ordered CIDR/port egress policy JSON |
| `--require-egress-policy` | `false` | Fail startup if no egress policy file is configured |
| `--dns-upstream <IP[:PORT]>` | `/etc/resolv.conf` | Repeatable upstream DNS server override |
| `--allow-host-port <port>` | *(none)* | Repeatable opt-in exposing host loopback `<port>` via the virtual gateway |
| `--allow-cidr <cidr>` | *(none)* | Repeatable explicit CIDR allow override (emits security warning) |
| `--no-preempt-unrouted-fnp` | `false` | Skip temporary disabling of unrouted `fnp*` interfaces |
| `--port-class <class>` | `virtual` | Virtual TUN port class: `virtual` or `ethernet` |
| `--once` | `false` | Exit on first target disconnect instead of retrying |
| `-q`, `--quiet` | `false` | Suppress terminal output and periodic stats lines |
| `-i`, `--ui-interval <dur>` | `1000ms` | Live stats refresh interval (e.g., `500ms`, `2s`) |

## Host Network Modes (`--ip-version`)

With `--ip-version auto` (the default), `ffx tether` probes host IPv4 and IPv6
routing reachability at startup so target routes and DNS responses match what
the host can route:

| Host Egress Environment | Target Routes Installed | DNS Proxy Behavior | Forwarding |
| :--- | :--- | :--- | :--- |
| **Dual-Stack** (`dual`) | `0.0.0.0/0` and `::/0` | Passes policy-filtered `A` and `AAAA` | Native IPv4 and IPv6 |
| **IPv4-Only** (`v4`) | `0.0.0.0/0` only | Suppresses `AAAA` (empty `NOERROR`) to prevent Happy Eyeballs stalls | Native IPv4 |
| **IPv6-Only / NAT64** (`v6`) | `0.0.0.0/0` and `::/0` | Passes `AAAA`; synthesizes `A` from `198.18.0.0/15` mapped to resolved IPv6 addresses | Native IPv6; guest IPv4 dials mapped IPv6 peer |

## Security and Egress Policy

Because development targets often allow shell or root access, `ffx tether`
treats the target as an untrusted peer and enforces all egress isolation on the
host.

### Default-Denied Ranges (`allow_public_only`)

Unless explicitly overridden via policy rules or CLI flags, the default
`allow_public_only` posture blocks all non-public ranges:

* **IPv4:** `0.0.0.0/8`, `127.0.0.0/8` (loopback), `169.254.0.0/16` (link-local
  and cloud metadata `169.254.169.254`), `10.0.0.0/8`, `172.16.0.0/12`,
  `192.168.0.0/16` (RFC 1918), `100.64.0.0/10` (CGNAT), `192.0.0.0/24`,
  `192.0.2.0/24`, `192.88.99.0/24`, `198.18.0.0/15`, `198.51.100.0/24`,
  `203.0.113.0/24`, `224.0.0.0/4` (multicast), `240.0.0.0/4` (reserved), and
  `255.255.255.255/32`.
* **IPv6:** `::/128`, `::1/128`, `::ffff:0:0/96`, `::/96`, `64:ff9b::/96`,
  `64:ff9b:1::/48`, `100::/64`, `2001::/32`, `2001:2::/48`, `2001:10::/28`,
  `2001:20::/28`, `2001:db8::/32`, `2002::/16`, `3fff::/20`, `fe80::/10`,
  `fec0::/10`, `fc00::/7` (ULA), and `ff00::/8` (multicast).

### Pluggable Egress Policy JSON

Deployments with additional internal or organizational CIDRs can supply a policy
file via `--egress-policy <path>` or the `ffx config` key `tether.egress_policy`
(pass `--require-egress-policy` to fail closed if no policy file is configured):

```json
{
  "version": 1,
  "default_action": "allow_public_only",
  "rules": [
    {
      "name": "deny_internal_ipv6",
      "action": "deny",
      "cidrs": ["2001:db8::/32"]
    },
    {
      "name": "allow_staging_https",
      "action": "allow",
      "cidrs": ["203.0.113.0/24"],
      "protocols": ["tcp", "udp"],
      "ports": [443]
    }
  ]
}
```

Evaluation order (first match wins):

1. Unconditional drop of IPv4-mapped (`::ffff:0:0/96`) and deprecated
   IPv4-compatible (`::/96`) IPv6 addresses.
2. Explicit CLI `--allow-host-port` (mapped from the virtual gateway to host
   loopback) and `--allow-cidr` overrides (emit a startup security warning).
3. Ordered `rules[]` from the policy JSON file.
4. `default_action`: `"allow_public_only"` (default) or `"deny_all"`.

## Unrouted `fnp*` Interface Preemption

On targets running Android over Starnix, interfaces matching the `fnp*` prefix
are bridged to Android's `ConnectivityManager` by a network provider that may
only expose a single active interface at a time. If another `fnp*` interface is
already online without a default route (for example, an Ethernet interface that
only holds a link-local IPv6 address), Android can remain pinned to that
unrouted interface instead of selecting the tether interface.

By default, `ffx tether` temporarily disables online `fnp*` interfaces that have
no default route, skipping any interface carrying the active `ffx` transport,
and re-enables them on graceful exit. Pass `--no-preempt-unrouted-fnp` to opt
out of this behavior.

## Machine Output Contract

When invoked with `ffx --machine json tether`, `VerifiedMachineWriter` emits
newline-delimited JSON events (`TetherMessage`):

```json
{"event":"ready","interface":"fnptun0","ipv4":"10.0.2.15/24","ipv6":"fd00:f0c5:1a::2/64","mtu":1500,"preempted_interfaces":[]}
{"event":"stats","tx_bytes":482910,"rx_bytes":2910442,"active_tcp":14,"active_udp":3,"dns_queries":47,"blocked_egress":2,"tx_dropped_frames":0}
{"event":"disconnected","reason":"frame transport closed"}
```

Sending `SIGINT` or `SIGTERM` triggers graceful teardown: drops target interface
and route handles, restores saved target DNS servers, and re-enables any
preempted `fnp*` interfaces.

## Building and Testing

```bash
# Run all hermetic host unit and back-to-back netstack3-core E2E tests:
fx bazel test --config=host //src/developer/ffx/tools/tether:all

# Build the host ffx-tether subtool binary:
fx build --host //src/developer/ffx/tools/tether
```
