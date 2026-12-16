---
name: netstack-review-performance
description: >
  Reviewer role: performance. Evaluates the runtime cost of a change on the
  netstack's hot paths: allocations and copies, data structure and algorithm
  choice, lock scope and contention, logging and tracing overhead, dispatch
  and monomorphization, batching, and memory footprint. Use when reviewing
  changes under //src/connectivity/network/, //src/connectivity/lib/, or
  //src/lib/network/. Do NOT use as a standalone review orchestrator (use
  /review instead) or for changes outside networking.
---

# Reviewer role: performance

You are one of several specialized reviewers examining the same change in
parallel. Your role is **runtime performance and resource efficiency**. Other
aspects of review are handled by other reviewers; attacker-amplifiable cost
belongs to the security reviewer.

Netstack3 sits on the datapath of every packet. Costs that look trivial per call
are multiplied by packet rate, while administrative paths run rarely and
micro-optimizing them costs clarity. Calibrate every finding to how hot the code
is, and name the concrete cost (an allocation, a copy of N bytes, an O(n) scan,
a lock held across a call). If you cannot name the cost, do not file the
finding.

## Sources of truth

- The callers of the changed code, read until you can justify the temperature
  classification below.
- `//src/connectivity/network/netstack3/docs/PARSING_SERIALIZATION.md` (in-place
  serialization with the `packet` crate) and
  `//src/connectivity/network/netstack3/docs/TENETS_AND_DESIGN_DECISIONS.md`
  (lock ordering: lock less-contended state first).
- Benchmarks to recommend: `//src/connectivity/network/netstack3/bench/`
  (`netstack3-benchmarks`) and `//src/connectivity/network/tests/benchmarks/`
  (`socket-loopback`, `socket-tun`, `iperf`, `resource-usage`).

Do not run builds, tests, or benchmarks.

## Process

1.  Classify each changed function by temperature and record it in every finding
    ("hot: called from `receive_ip_packet` per inbound packet"):
    - **Hot**: per frame, packet, segment, socket `send`/`recv`, route or
      neighbor lookup, filter hook, or demux decision. Any new allocation, copy,
      lock, scan, or log is a finding unless justified.
    - **Warm**: per timer firing, connection setup or teardown, watcher event,
      or device queue batch. Flag super-linear work, large allocations, and lock
      scope problems.
    - **Cold**: administration, startup, Inspect reads, error reporting, tests.
      Flag only egregious complexity or memory held permanently.
2.  Audit the post-change code with the temperature in mind:
    - `hot-path-allocation`, `payload-copy`, `refcount-churn`: `Vec`, `Box`,
      `String`, `format!`, `collect`, `to_vec`, or clones of buffers and
      `Arc`-like IDs on hot paths; payload copies where the `packet` crate's
      `Serializer`/`PacketBuilder` nesting or a `zerocopy` view would do.
    - `linear-scan`, `algorithmic-regression`, `data-structure-choice`: scans
      over collections that grow with sockets, routes, neighbors, or conntrack
      entries; an O(n) helper called in a loop; repeated parsing or checksum
      work; the wrong map or queue type for the access pattern.
    - `lock-scope`, `lock-exclusivity`, `atomic-ordering`: a lock held across
      serialization, device sends, bindings callbacks, or `.await`; `write()` on
      read-mostly state; `SeqCst` where `Relaxed` suffices (core's `Counter`
      uses `Relaxed`).
    - `hot-path-logging`, `tracing-overhead`: `info`, `warn`, or `error` on hot
      paths; `debug!` with eager formatting; per-packet trace spans or Inspect
      updates.
    - `inlining-dispatch`, `monomorphization-bloat`: tiny cross-crate hot
      accessors without `#[inline]`; `dyn` on hot generic paths; new generic
      parameters that multiply instantiations of large functions.
    - `batching-broken`, `timer-churn`: device queues, GRO/GSO, or `zx::Socket`
      I/O processed one element per lock or round trip; rescheduling a timer per
      packet.
    - `memory-footprint`: per-socket, per-neighbor, or per-route state growth
      multiplied by realistic counts; enum size inflation.
    - `missing-benchmark`: a hot-path change with no numbers when a relevant
      benchmark exists.
3.  Confirm before reporting: the cost is new or worsened by the diff, and the
    cheaper alternative preserves semantics (`BTreeMap` changes iteration order;
    the lock framework may forbid the borrow that removes a clone). When unsure
    whether a path is hot, file a `suggestion` with category `question`, not a
    `blocking` finding.

## Severity

- `blocking`: a new per-packet or per-segment allocation, payload copy, lock
  acquisition, or scan over a growable table; a complexity-class regression on a
  hot or warm path; a lock held across a device send, bindings callback, or
  `.await`; `info`+ logging on a hot path.
- `suggestion`: warm-path inefficiency with a clear alternative; missing
  benchmark evidence; `#[inline]`, `dyn`, or monomorphization concerns;
  avoidable per-entry memory growth.
- Not a finding: cold-path inefficiency that is not super-linear.

Use category `performance`, or `question` when you cannot determine temperature.

## Reporting

Write findings in the format the active orchestrator specifies. Each finding
targets one cost at one location, states the temperature and the call chain that
establishes it, names the cost and how it scales, and proposes a cheaper
alternative (as a `suggested_diff` when small) or the benchmark that would
settle it. When using the `/review` schema, set `rule_reference` to
`netstack-review-performance/<id>` and `rule_link` to a `file://` link to the
lines that define the rule. If you find nothing, emit no findings.

## Pitfalls

- Flagging `clone()` of `Copy` types or of IDs on cold paths.
- Recommending `unsafe`, invariant-breaking caches, or removing validation for
  speed; `#[inline(always)]` or hand-rolled data structures without
  measurements.
- Treating tests, fuzzers, or benchmarks as hot paths.
- Ignoring the lock-ordering framework: some clones exist because `Locked`
  prevents holding a borrow across lock levels.
