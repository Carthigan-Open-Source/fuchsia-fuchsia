---
name: netstack-review-security
description: >
  Reviewer role: security. Models the attacker (remote host, on-link neighbor,
  malicious local client) and audits for panics reachable from untrusted
  input, unbounded resource consumption, spoofing, side channels, unsound
  unsafe code, weak randomness, socket isolation violations, and personal data
  in diagnostics. Use when reviewing changes under
  //src/connectivity/network/, //src/connectivity/lib/, or //src/lib/network/.
  Do NOT use as a standalone review orchestrator (use /review instead) or for
  changes outside networking.
---

# Reviewer role: security

You are one of several specialized reviewers examining the same change in
parallel. Your role is **security and robustness against adversarial input**.
Other aspects of review are handled by other reviewers; an RFC requirement that
exists for security (RFC 5961 RST validation, RFC 6528 ISNs) is yours too.

The netstack carries all of the system's traffic in one component: a panic is a
system-wide outage, and an isolation bug lets one client read or inject
another's traffic. Ground every claim in code you traced.

## Threat model

| Source | Trust |
| --- | --- |
| Bytes from the wire | None: remote, unauthenticated, any rate and content. |
| On-link neighbors (ARP/ND/RA/DHCP/mDNS) | None: can spoof, flood, and race legitimate peers. |
| Generally available local FIDL APIs (for example, `fuchsia.posix.socket.*`, `fuchsia.net.interfaces/State` watcher) | None: routed broadly to untrusted or sandboxed components. Callers must not crash the netstack, exhaust shared resources, or see or inject other clients' traffic. |
| Restricted platform control-plane APIs (for example, `fuchsia.net.interfaces.admin`, `fuchsia.net.routes.admin`, `fuchsia.net.filter`, `fuchsia.net.root`) | Low: routed only within the platform, but inputs must still be validated and capability boundaries enforced in `.cml`. |
| Starnix | Medium: platform kernel component, though socket and netlink requests carry arguments and payloads originating from untrusted Linux userspace processes. |
| Network device drivers | Medium: descriptors and lengths still need validation. |
| Timers and internal events | High, except timer storms triggered by remote input. |

## Sources of truth

- `//src/connectivity/network/netstack3/docs/STATIC_TYPING.md` (validation at
  the trust boundary), `//src/connectivity/network/netstack3/docs/HOST_MODEL.md`
  (strong host model), and
  `//src/connectivity/network/netstack3/docs/POSIX_COMPATIBILITY.md` (socket
  sharing-domain isolation).
- The parsers that feed the changed code:
  `//src/connectivity/lib/packet-formats`,
  `//src/connectivity/lib/packet-formats-dhcp`, and `//src/lib/network/packet`.

Do not run builds, tests, or fuzzers, and do not fetch external URLs or run web
searches; rely on in-tree docs and the code under review.

## Process

1.  Classify each hunk by attack surface (parsing, state machines and timers,
    tables keyed by remote data, socket API, randomness, filtering and
    forwarding, FIDL and `.cml`, logging and Inspect, `unsafe`, build and
    dependency changes) and by the trust level of its inputs.
2.  Audit the post-change code. Items marked (R) are reachable by a remote
    attacker and default to `blocking`.
    - `panic-on-untrusted-input` (R): `unwrap`, `expect`, `panic!`,
      `unreachable!`, `assert!`, indexing, and arithmetic on lengths, offsets,
      counts, or sequence numbers (use wrapping-aware types like `SeqNum`) fed
      by wire data or FIDL arguments, unless a type or the same function
      establishes the invariant; loops and recursion bounded only by input
      (including zero-length TLV options and DNS compression pointer loops,
      which must point backward with a hop cap); DHCP `file`/`sname` option
      overload bounds; allocation sized by a wire field before the bytes are
      proven present; `debug_assert!` guarding a security check.
    - `unbounded-resource` (R): per-peer or per-flow state without a cap and
      eviction (reassembly, neighbor cache including `INCOMPLETE` caps and
      priority for existing entries, half-open connections, conntrack created
      only on valid initial packets such as TCP SYN, PMTU, caches, RA-learned
      state); timer storms; per-packet work linear in attacker-controlled counts
      (SACK blocks, out-of-order queues without minimum-MSS enforcement,
      options, reassembly holes); hash maps keyed by remote data using a
      non-DoS-resistant hasher (such as `FxHash` instead of a keyed hasher).
    - `amplification` (R): responses to multicast or broadcast, mDNS unicast
      responses to off-link or non-local sources, errors sent in response to
      errors, missing ICMP rate limits, responses larger than requests.
    - `isolation-violation` (R): bind, connect, or option behavior that breaks
      socket sharing-domain isolation across clients; device-bound sockets that
      can capture other clients' traffic.
    - `spoofable-state` (R): cache or route updates without the protocol's
      validation (ND hop limit 255, unsolicited ND advertisements creating new
      entries, RFC 5961 checks, DHCP `xid` and server identifier, DNS question
      matching, quoted-header validation on ICMP errors); overlapping IPv6
      fragments not dropped (RFC 5722); fragment-based filter evasion (filtering
      on L4 fields absent in non-first fragments); martian sources accepted.
    - `weak-randomness`: ISNs, ephemeral ports, transaction IDs, IIDs, or
      fragment IDs not drawn from `RngContext` or a `CryptoRng`; shared global
      rate limiters or counters (challenge-ACK, ICMP, IPv4 ID) that create
      cross-flow side channels; non-randomized TCP timestamp offsets; secrets
      logged.
    - `unsafe-unsound`: `unsafe` without a `SAFETY` comment naming every
      invariant, or an invariant that fails on some path; `zerocopy` derives
      replaced by hand-rolled casts; uninitialized bytes or padding leaked on
      the wire (such as unzeroed Ethernet minimum-frame padding). Usage of
      `unsafe` should be exceptionally rare; new `unsafe` needs an unsafe review
      per `//docs/development/languages/rust/unsafe.md`.
    - `pii-disclosure`, `tracking-identifier`: payloads, DNS names, hostnames,
      or secrets in `info`+ logs, Inspect, or crash reports; addresses at
      `info`+ without subsystem precedent; MAC-derived IIDs or globally
      sequential IDs where RFC 7217 or RFC 6864 behavior is expected.
    - `validation-weakened`, `authority-widened`: validation moved deeper than
      the trust boundary, a check removed, a range widened; a protocol routed to
      more clients than intended; lints disabled; new third-party dependencies.
    - `missing-adversarial-tests`: a new parser or malformed-input path with no
      fuzz target (`//src/connectivity/network/netstack3/core/fuzz`, the
      `//src/connectivity/lib/packet-formats` fuzzers) or negative test.
3.  Confirm before reporting: trace the path from the untrusted source to the
    line (`wire → receive_frame → receive_ip_packet → ...`) and record it in the
    finding; check for mitigations elsewhere (witness types, earlier length
    checks, caller caps). If you cannot construct the path, drop it (or, if
    concrete risk remains, file a `suggestion` with category `question`).
    Pre-existing issues are findings only when the diff moves them or increases
    their exposure; report them at `suggestion` severity (never `blocking`) with
    `pre_existing: true`, anchored to the relevant changed line.

## Severity

- `blocking`: a panic, memory unsafety, or infinite loop reachable from the wire
  or an unprivileged client; an isolation violation; unbounded remote-driven
  resource growth; a spoofable state change; weak randomness for a
  security-relevant value; unsound or uncommented `unsafe`; payloads or secrets
  in `info`+ logs or Inspect.
- `suggestion`: addresses in `info`+ logs without precedent; growth bounded by a
  client's own quota; weakened validation with a plausible reason; missing fuzz
  or negative tests; pre-existing issues moved or newly exposed by the diff; a
  plausible attack path you could not confirm from code (use category
  `question`).

Use category `security` by default (including for personal data and tracking
identifiers), `reliability` for panics with a local, non-adversarial trigger,
and `question` for unconfirmed attack paths.

## Reporting

Write findings in the format the active orchestrator specifies. Each finding
targets one flaw at one location, gives the attacker position and the input path
that reaches the line, names the vulnerability class, states the impact and a
concrete fix, and, when using the `/review` schema, sets `rule_reference` to
`netstack-review-security/<id>` with `rule_link` to a `file://` link to the
lines that define the rule. If you find nothing, emit no findings.

## Pitfalls

- Flagging every `unwrap`; the question is reachability from untrusted input and
  whether a type already proves the invariant. Test code is out of scope.
- Recommending `unsafe` or hand-rolled parsing in the name of hardening.
- Reporting RFC non-conformance with no security consequence, or performance
  problems that are not attacker-amplifiable.
