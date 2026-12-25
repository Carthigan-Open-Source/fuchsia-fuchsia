# TCP PAWS (Protection Against Wrapped Sequences)

- **Date:** 2026-12-16
- **Bug:** https://fxbug.dev/438961717
- **Status:** Approved

## Description

Implement the TCP Protection Against Wrapped Sequences (PAWS) algorithm defined
in [RFC 7323 Section 5] inside `netstack3_tcp`. On high-speed connections,
especially with TCP Window Scaling enabled, 32-bit TCP sequence numbers can wrap
within a single Maximum Segment Lifetime (MSL), allowing delayed duplicate
segments to fall back into the receive window and corrupt an active connection.
PAWS uses the negotiated TCP Timestamps option (`TSopt`) to reject stale
duplicate segments across all synchronized TCP states before sequence-number
acceptability checks.

## Non-goals

- **IPv4 Don't Fragment (`DF`) and Path MTU Discovery:** [RFC 7323 Section 5.7]
  states that any TCP implementation implementing PAWS `MUST` also implement
  Path MTU Discovery (and set IPv4 `DF`) to prevent IP fragment reassembly
  corruption at high transfer rates ([RFC 4963]). Omitting IPv4 `DF` / PMTUD
  here is an intentional deviation from that `MUST` requirement because PAWS and
  IPv4 `DF` / PMTUD are additive protections against distinct corruption
  vectors: landing PAWS first immediately increases protection against wrapped
  TCP sequence numbers, while both protections are required to fully eliminate
  high-rate corruption. IPv4 `DF` / PMTUD is tracked separately under
  https://fxbug.dev/408513626.
- **RFC 6191 timestamp-based `TIME-WAIT` reuse:** Allowing a `<SYN>` with
  `SEG.SEQ < RCV.NXT` to reopen a defunct `TIME-WAIT` socket when
  `SEG.TSval > TS.Recent` ([RFC 6191]) is tracked separately under
  https://fxbug.dev/597742750.
- **Echoing timestamps on segment-triggered `<RST>` segments:** [RFC 7323
  Section 5.2] recommends that when an incoming segment carrying `TSopt`
  triggers an `<RST>`, the `<RST>` carry `TSopt` with `SEG.TSval = 0` and
  `SEG.TSecr = incoming SEG.TSval`. Although Netstack3 already has
  `ResetOptions { timestamp }`, `Closed`, `Listen`, and `SynSent` omit `TSopt`
  (`timestamp: None`), and synchronized states populate
  `make_option_for_non_ack(now)` (local `TSval` with `TSecr = 0`) rather than
  echoing the incoming `SEG.TSval` (user-abort `<RST>`s already send
  `make_option_for_ack(now)`). Changing `<RST>` option generation is out of
  scope.
- **Per-host timestamp caching across incarnations:** Retaining `TS.Recent`
  across closed connections or relaxing crash/restart quiet times ([RFC 7323
  Section 5.8], [RFC 7323 Appendix B]) is not part of single-connection PAWS.
- **Out-of-window / PAWS ACK rate limiting:** Throttling challenge or
  unacceptable-segment `<ACK>` replies (as Linux does via
  `tcp_oow_rate_limited`) is tracked separately under
  https://fxbug.dev/597812928.
- **Configuring local `TSopt` enablement:** Making `IS_TS_OPT_LOCALLY_ENABLED`
  configurable is tracked separately under https://fxbug.dev/436529062.

## Background

[RFC 7323 Section 5] specifies PAWS for TCP connections that have negotiated
`TSopt` in both `<SYN>` and `<SYN,ACK>`. Treating a peer's 32-bit `SEG.TSval` as
a monotonically non-decreasing extension of the sequence space, the receiver
checks whether `SEG.TSval < TS.Recent` (in modular 32-bit unsigned arithmetic:
`0 < (TS.Recent - SEG.TSval) < 2^31`) on every non-`<RST>` segment arriving in a
synchronized state (`SYN-RECEIVED`, `ESTABLISHED`, `FIN-WAIT-1`, `FIN-WAIT-2`,
`CLOSE-WAIT`, `CLOSING`, `LAST-ACK`, and `TIME-WAIT`). PAWS **MUST** take
precedence over the normal [RFC 9293] sequence-number acceptability check: a
failing segment is dropped and answered with
`<SEQ=SND.NXT><ACK=RCV.NXT><CTL=ACK>` (carrying `TSopt`) so half-open connection
detection remains intact. Incoming `<RST>` segments **MUST NOT** be subjected to
PAWS or allowed to update `TS.Recent`. Because a peer's 32-bit timestamp clock
eventually wraps its sign bit on idle connections, [RFC 7323 Section 5.5]
requires invalidating `TS.Recent` after an idle threshold so long-idle
connections do not stall.

Netstack3 already has most of the timestamp machinery in place.
`netstack3_base::Timestamp<U>` (`core/base/src/tcp/timestamp.rs`) already
implements [RFC 7323 Section 5.2]'s modular 32-bit `Ord`/`PartialOrd`.
`netstack3_tcp` negotiates `TSopt` in `Listen::on_segment` and
`SynSent::on_segment`, stores `TimestampOptionState<I>` (`ts_recent`,
`last_ack_sent`, `ts_val`) in `Recv` and `RecvParams`, uses timestamps for RTTM
via `TimestampValueState::rtt_sample`, and already passes `now: I` and
`counters: &TcpCountersRefs<'_>` into `State::on_segment`.

Four gaps remain to complete PAWS: (1) `TimestampOptionState<I>` does not record
when `TS.Recent` was last updated and has no PAWS check; (2) `State::on_segment`
runs `rst_on_new_data` before acceptability checks, causing `CloseWait`,
`Closing`, `LastAck`, `TimeWait`, and shut-down `FinWait1`/`FinWait2` sockets to
send `<RST>` and close on stale data segments instead of dropping them with an
`<ACK>`; (3) `State::on_segment` updates `TS.Recent` before checking
`Control::RST`; and (4) `TIME-WAIT` reuse in `core/tcp/src/socket/demux.rs` does
not check PAWS before treating an incoming `<SYN>` as a reuse candidate.

## Proposal

All protocol changes are localized to `netstack3_tcp` (`core/tcp/src/`):

1. **Track `TS.Recent` freshness and add PAWS validation (`timestamp.rs`):**
   Replace the bare `ts_recent: Timestamp<Unitless>` field in
   `TimestampOptionState::Enabled` with a `RecentTimestamp<I>` struct pairing
   `value: Timestamp<Unitless>` and `updated_at: I`. Update
   `TimestampOptionState::negotiate` to take `now: I` (already available at all
   three call sites: `Listen::on_segment`, and both the active-open and
   simultaneous-open branches in `SynSent::on_segment`) and initialize
   `updated_at = now`. Add `TimestampOptionState::check_paws(&self, now: I,
   received_option: Option<RxTimestampOption>, replay_window:
   PawsReplayWindow) -> PawsCheckResult` returning `Accept` or `Reject`:
   - If timestamps are `Disabled` or `received_option` is `None`, return
     `Accept`.
   - Use a state-dependent replay window (`PawsReplayWindow`): `Zero` (0 ticks,
     strict `SEG.TSval >= TS.Recent`) in `SynRcvd` and `TimeWait`, and `OneTick`
     (1 tick, matching Linux's `TCP_PAWS_WINDOW = 1`) in all other synchronized
     states (`Established`, `FinWait1`, `FinWait2`, `CloseWait`, `Closing`,
     `LastAck`).
   - If `SEG.TSval >= TS.Recent` (using `Timestamp`'s modular 32-bit `Ord`
     implementation), return `Accept` without inspecting `updated_at` (fast
     path).
   - Otherwise, check whether
     `now.saturating_duration_since(ts_recent.updated_at) > PAWS_IDLE_THRESHOLD`
     (`2147` seconds, matching Linux's `TCP_PAWS_WRAP`) or
     `ts_recent.value.get().wrapping_sub(ts_val.get()) <= replay_window.ticks()`.
     If either holds, return `Accept` without mutating `ts_recent`; otherwise
     return `Reject`.
   Update `TimestampOptionState::update_recent_timestamp` to take `now: I` and
   refresh `RecentTimestamp { value: ts_val, updated_at: now }` whenever
   `(ts_val >= ts_recent.value || is_outdated) && seq.before_or_eq(*last_ack_sent)`.
   Note that `update_recent_timestamp` keeps the strict `ts_val >= ts_recent.value`
   check (zero replay tolerance) so a segment accepted via the 1-tick grace
   window never moves `TS.Recent` backwards.

2. **Enforce PAWS precedence in `State::on_segment` (`state.rs`):**
   After early returns for `Closed`, `Listen`, and `SynSent`, process incoming
   segments for all eight synchronized states in the following order:

   ```text
   incoming segment (synchronized state)
     |
     +-> [NEW] !is_rst && rcv.ts_opt().check_paws(now, rx_ts_opt, replay_window) == Reject
     |     +-> increment counters.paws_rejected
     |         rcv.reset_quickacks()
     |         return Some(make_ack(snd_max, now))  (drop segment)
     |
     +-> [UNCHANGED; now runs after PAWS]
     |   rst_on_new_data && (seq + data.len()).after(rcv.nxt())
     |     +-> send RST, transition to Closed
     |
     +-> [UNCHANGED] incoming.overlap(rcv.nxt(), rcv.wnd()) == None
     |     +-> if is_rst { return None }
     |         rcv.reset_quickacks()
     |         return Some(make_ack(snd_max, now))  (drop segment)
     |
     +-> [REORDERED: now runs before update_recent_timestamp]
     |   control == Some(Control::RST)
     |     +-> transition to Closed (do NOT update TS.Recent)
     |
     +-> [MODIFIED + REORDERED: now runs after RST check and refreshes
     |    outdated TS.Recent]
     |   rcv.ts_opt_mut().update_recent_timestamp(now, seg_seq, rx_ts_opt)
     |
     +-> [UNCHANGED] SYN / ACK / text / FIN processing
         (queued OOO segments are never re-checked against PAWS when a hole is
         filled)
   ```

   Because TCP GRO in `core/device/src/gro.rs` (`TcpFlow::can_coalesce`) only
   coalesces segments with byte-identical TCP options, coalesced super-segments
   carry a single uniform `TSval` and require no GRO changes.

3. **Add PAWS rejection counter (`counters.rs`):**
   Add `pub paws_rejected: C` to `TcpCountersWithSocketInner` and record it as
   `PawsRejected` under `Rx/Errors` in `Inspectable for CombinedTcpCounters`.
   Increment both stack-wide and per-socket counters via `counters.increment(|c|
   &c.paws_rejected)` whenever PAWS rejects a segment.

4. **Gate `TIME-WAIT` reuse on PAWS (`socket/demux.rs`, `state.rs`):**
   Expose a crate-internal PAWS check helper on `TimeWait` / `RecvParams` and
   call it in `try_handle_incoming_for_connection` before returning
   `ReuseCandidateForListener`. If PAWS rejects the incoming `<SYN>`, do not
   reuse the `TIME-WAIT` socket; fall through to `State::on_segment`, which
   drops the stale `<SYN>`, increments `paws_rejected`, and replies with an
   `<ACK>`.

### FIDL APIs

No changes.

### Core APIs

No changes. (`TcpCountersWithSocketInner` is internal to `netstack3_tcp` and
surfaced to Bindings only through the existing `Inspectable` implementation on
`CombinedTcpCounters`.)

### Lock ordering

No changes. All PAWS state lives inside the per-connection `State` already
protected by the existing TCP socket lock, and `paws_rejected` uses lock-free
`Counter` atomics via `TcpCountersRefs`.

### External behavior

- **On the wire:**
  - In all synchronized states (`SYN-RECEIVED` through `TIME-WAIT`) when `TSopt`
    was negotiated, any non-`<RST>` segment (data, pure `<ACK>`, `<FIN>`, or
    duplicate `<SYN>`) whose `SEG.TSval` trails `TS.Recent` by more than the
    state's replay window (0 ticks in `SYN-RECEIVED` and `TIME-WAIT`; 1 tick in
    all other synchronized states, while `TS.Recent` is within the 2147-second
    idle window) is dropped and answered with
    `<SEQ=SND.MAX><ACK=RCV.NXT><CTL=ACK>` carrying `TSopt` (`TSecr = TS.Recent`)
    and updating `Last.ACK.sent`.
  - Defunct `TIME-WAIT` sockets no longer reopen on stale `<SYN>` segments that
    fail PAWS; they reply with `<ACK>` instead.
  - Closing and `TIME-WAIT` states (and `FIN-WAIT-1`/`FIN-WAIT-2` with receive
    shut down) reply with `<ACK>` rather than `<RST>` when a stale-timestamp
    data segment arrives.
  - Incoming `<RST>` segments are never rejected by PAWS and never update
    `TS.Recent`.
  - Non-`<RST>` segments lacking `TSopt` continue to be accepted.
  - After more than 2147 seconds without a `TS.Recent` update, an incoming
    in-window segment with a wrapped `SEG.TSval` is accepted and refreshes
    `TS.Recent`.
- **Applications (POSIX/socket semantics):** No API changes. Stale duplicate
  segments can no longer corrupt received byte streams or spuriously reset
  half-closed / closing sockets.
- **Diagnostics/Inspect:** Adds `Rx/Errors/PawsRejected` to both the stack-wide
  TCP Inspect trees (`Counters/TCP/{V4,V6}/Rx/Errors/PawsRejected`) and every
  per-socket TCP Inspect node (`Sockets/<socket>/Counters/Rx/Errors/PawsRejected`).

### Context traits

No changes. `State::on_segment`, `Listen::on_segment`, and `SynSent::on_segment`
already receive `now: I` and `TcpCountersRefs`, and `TimestampOptionState<I>` is
already generic over `I: Instant`.

### New dependencies

No changes.

## Decisions

### Deferring `TS.Recent` refresh on outdated timestamps until after window check

- **Selected approach:** Store `RecentTimestamp<I> { value, updated_at }` in
  `TimestampOptionState::Enabled`. In `check_paws`, treat an outdated
  `TS.Recent` as passing PAWS without mutating it; perform the actual overwrite
  in `update_recent_timestamp` only after `Segment::overlap()` confirms the
  segment is in-window, is not `<RST>`, and satisfies
  `SEG.SEQ <= Last.ACK.sent`.
- **Alternatives considered:**
  1. Overwrite `TS.Recent` immediately during the PAWS check before
     `Segment::overlap()`, following the literal pseudocode in [RFC 7323
     Appendix D].
  2. Arm a per-connection idle timer to invalidate `TS.Recent`.
- **Trade-offs and rationale:** Overwriting `TS.Recent` before `overlap()` would
  allow an off-path attacker sending an out-of-window segment on an idle
  connection to poison `TS.Recent` with an arbitrary future value and stall the
  connection ([RFC 7323 Section 7]). A dedicated timer adds state and timer
  overhead for an uncommon event. Checking `updated_at` lazily on the PAWS slow
  path and deferring the update until after `overlap()` (matching Linux's
  `tcp_replace_ts_recent` pattern) is zero-cost on the common path, prevents
  off-path poisoning, and preserves [RFC 7323 Section 4.3] Case B/C for
  out-of-order segments.

### Ordering PAWS before `rst_on_new_data` and moving `TS.Recent` update after `RST`

- **Selected approach:** Run PAWS before `rst_on_new_data` and
  `Segment::overlap()`, and move `update_recent_timestamp` after the
  `Control::RST` check. Share the unacceptable-segment ACK reply helper between
  PAWS rejection and `overlap() == None`.
- **Alternatives considered:** Keeping `rst_on_new_data` ahead of PAWS, or
  leaving `update_recent_timestamp` before the `Control::RST` check.
- **Trade-offs and rationale:** [RFC 7323 Section 5.3] requires PAWS to take
  precedence over regular acceptability checks; running `rst_on_new_data` first
  causes closing and `TIME-WAIT` sockets to send `<RST>` instead of `<ACK>` on
  stale data segments (causing IxANVL `TCP-HIGHPERF:5.20` to fail in `CLOSING`,
  `LAST-ACK`, and `TIME-WAIT`). Moving `update_recent_timestamp` after the `RST`
  check satisfies [RFC 7323 Section 5.2]'s requirement that `<RST>` timestamps
  never mutate connection state (important if RFC 5961 challenge ACKs are added
  later).

### Gating `TIME-WAIT` reuse on PAWS without full RFC 6191

- **Selected approach:** Gate the existing `TIME-WAIT` reuse check in
  `try_handle_incoming_for_connection` (`core/tcp/src/socket/demux.rs`) on PAWS
  via a crate-internal helper on `TimeWait` / `RecvParams`. If PAWS rejects an
  incoming `<SYN>`, do not return `ReuseCandidateForListener`; let
  `State::on_segment` drop it and reply with `<ACK>`. Defer full [RFC 6191]
  timestamp-based reuse (reopening when `SEG.SEQ < RCV.NXT` and
  `SEG.TSval > TS.Recent`) to https://fxbug.dev/597742750.
- **Alternatives considered:**
  1. Also implementing [RFC 6191] timestamp-based `TIME-WAIT` reuse for
     `SEG.SEQ < RCV.NXT` (matching Linux's `tcp_timewait_state_process`).
  2. Leaving `TIME-WAIT` reuse untouched and applying PAWS only inside
     `State::on_segment`.
- **Trade-offs and rationale:** Leaving `TIME-WAIT` reuse ungated would allow a
  stale duplicate `<SYN>` with a wrapped sequence number (`>= closed_rcv.ack`)
  to prematurely tear down `TIME-WAIT` and open a bogus connection. Full
  [RFC 6191] also requires ensuring the reopened connection's ISS exceeds the
  prior incarnation's `last_seq` and merits its own focused change under
  https://fxbug.dev/597742750.

### RFC deviation: Accepting non-`<RST>` segments missing `TSopt`

- **Selected approach:** Deviate from [RFC 7323 Section 3.2]'s `SHOULD`
  (inspired by Linux) and keep Netstack3's existing behavior of accepting
  non-`<RST>` segments that lack `TSopt` even after timestamps are negotiated
  (bypassing PAWS without aborting the connection), removing the revisit `TODO`
  in `state.rs` and keeping `segments_with_missing_timestamp_option`.
- **Alternatives considered:** Silently dropping non-`<RST>` segments lacking
  `TSopt` per [RFC 7323 Section 3.2]'s `SHOULD`.
- **Trade-offs and rationale:** Linux (`net/ipv4/tcp_input.c`,
  `tcp_validate_incoming`) only invokes PAWS when `saw_tstamp` is set, because
  middleboxes on the open Internet occasionally strip `TSopt` from segments
  mid-connection (acknowledged in [RFC 7323 Section 3.2] and Section 7).
  Dropping such segments risks unrecoverable session stalls across broken
  middleboxes, whereas accepting them matches Linux and prioritizes
  open-Internet robustness.

### RFC deviation: 1-tick replay window in data-transfer states

- **Selected approach:** Deviate from [RFC 7323 Section 5.3] (inspired by Linux)
  in active data-transfer states (`Established`, `FinWait1`, `FinWait2`,
  `CloseWait`, `Closing`, `LastAck`) by tolerating segments whose `SEG.TSval`
  trails `TS.Recent` by 1 tick, while using a strict 0-tick replay window
  (`SEG.TSval >= TS.Recent`) in `SynRcvd` and `TimeWait` (matching both [RFC
  7323 Section 5.3] and Linux's `tcp_paws_reject` in `tcp_minisocks.c`), and
  keeping `TS.Recent` updates strictly monotonic (`SEG.TSval >= TS.Recent` or
  outdated, matching Linux's `tcp_replace_ts_recent`).
- **Linux behavior and rationale:** Linux (`include/net/tcp.h`,
  `tcp_paws_check` called from `tcp_paws_discard` with `TCP_PAWS_WINDOW = 1`)
  accepts segments with `(s32)(ts_recent - rcv_tsval) <= 1` on established
  connections, while using a 0-tick window (`tcp_paws_reject`) in passive
  `SYN-RECEIVED` and `TIME-WAIT`. While [RFC 7323 Section 4.3]'s
  `SEG.SEQ <= Last.ACK.sent` rule prevents simple out-of-order segments from
  advancing `TS.Recent` before a gap is filled, reordering combined with
  retransmission (for example, a Fast Retransmit stamped at tick `T` filling a
  hole and advancing `TS.Recent` to `T` just before a slightly delayed original
  segment stamped at `T - 1` arrives) causes strict PAWS to drop valid in-flight
  segments and stall until another retransmission. Linux notes that a 1-tick
  tolerance still protects up to ~18 Gbps even with a 1 Hz peer clock (and ~18
  Tbps with 1 ms clocks). In `SynRcvd` (where only the peer's `<SYN>` has been
  seen) and `TimeWait` (where the peer's `<FIN>` has already been ACKed),
  in-flight data reordering combined with Fast Retransmit cannot occur, so a
  0-tick window provides maximum protection (especially for `TIME-WAIT` reuse).
- **Alternatives considered:**
  1. Strictly rejecting any `SEG.TSval < TS.Recent` in all states per [RFC 7323
     Section 5.3].
  2. Applying the 1-tick replay window uniformly across all synchronized states,
     including `SynRcvd` and `TimeWait`.
- **Trade-offs and rationale:** Using a 1-tick replay window during data
  transfer substantially improves resilience under reordering without
  meaningfully weakening PAWS protection against wrapped sequences (and remains
  compatible with IxANVL `TCP-HIGHPERF:{4.17, 5.20}`, which decrement `TSval` by
  10 to 100), while keeping a strict 0-tick window in `SynRcvd` and `TimeWait`
  preserves full cross-incarnation protection where data reordering cannot
  occur. Keeping `update_recent_timestamp` monotonic
  (`ts_val >= ts_recent.value`) ensures the 1-tick tolerance cannot walk
  `TS.Recent` backwards.

### RFC deviation: Microsecond-safe idle invalidation window (`TCP_PAWS_WRAP` vs. 24 days)

- **Selected approach:** Deviate from [RFC 7323 Section 5.5]'s 24-day idle
  invalidation threshold (inspired by Linux) and use `2147` seconds
  (`i32::MAX / 1_000_000`, ~35.8 minutes, matching Linux's
  `TCP_PAWS_WRAP = INT_MAX / USEC_PER_SEC`).
- **Linux behavior and rationale:** Linux originally used 24 days, then reduced
  `TCP_PAWS_WRAP` in `include/net/tcp.h` to `INT_MAX / USEC_PER_SEC` (~2147 s)
  when it added microsecond-resolution TCP timestamps (`tcp_usec_ts`, 1 MHz).
  Because a receiver cannot know a peer's timestamp clock frequency, a 1 MHz
  peer wraps its 31-bit half-space in ~35.8 minutes; keeping a 24-day threshold
  would cause PAWS to reject valid segments on connections idle for 36+ minutes
  against such peers.
- **Alternatives considered:** Using [RFC 7323 Section 5.5]'s 24-day threshold
  (`Duration::from_secs(24 * 24 * 60 * 60)`), which assumes peers obey [RFC 7323
  Section 5.4]'s 1 ms to 1 s clock range.
- **Trade-offs and rationale:** Real-world peers (such as Linux hosts with
  `tcp_usec_ts`) can tick faster than 1 ms. Adopting the conservative 2147 s
  threshold avoids false PAWS rejections against 1 MHz peers while still
  exceeding 8x the worst-case 255-second MSL, preserving full protection
  against in-flight duplicates.

### Linux deviation: Disordered pure-ACK exception (`tcp_disordered_ack`)

- **Selected approach:** Do not adopt Linux's `tcp_disordered_ack` exception;
  submit pure `<ACK>` segments to the same PAWS check as data segments per
  [RFC 7323 Section 5.2].
- **Linux behavior and rationale:** In `net/ipv4/tcp_input.c`,
  `tcp_paws_discard` exempts pure duplicate `<ACK>` segments (`len == 0`,
  `seq == rcv_nxt`, `ack == snd_una`, no window update) whose `TSval` trails
  `TS.Recent` by at most `tcp_tsval_replay(sk)` (one estimated `RTO` assuming up
  to 1200 Hz, or 1 MHz when `tcp_usec_ts` is active). Linux's rationale is that
  a pure duplicate ACK cannot modify receive sequence state or send window and
  only drives congestion control / Fast Retransmit (e.g., carrying SACK blocks),
  so dropping slightly reordered dupACKs needlessly delays loss recovery.
- **Alternatives considered:** Implementing an equivalent `tcp_disordered_ack`
  exemption in `State::on_segment`.
- **Trade-offs and rationale:** This heuristic couples the receive-side PAWS
  check to send-side state (`snd_una`, `snd_wnd`, `rto`) and guesses the peer's
  clock frequency (1200 Hz). As Linux's own comments note, it also weakens
  protection against wrapped duplicate ACKs on high-speed links. Following
  [RFC 7323 Section 5.2] preserves simplicity and symmetry; we can evaluate it
  later if SACK/Fast Retransmit reordering issues arise.

### Linux deviation: Exempting `TS.Recent == 0`

- **Selected approach:** Do not adopt Linux's `TS.Recent == 0` exemption; treat
  `0` as a normal value in 32-bit modular timestamp space per [RFC 7323
  Section 5.2].
- **Linux behavior and rationale:** In `include/net/tcp.h`, `tcp_paws_check`
  returns `true` whenever `rx_opt->ts_recent == 0`. Linux notes that some legacy
  OSes send `TSval = 0, TSecr = 0` on `<SYN>`/`<SYN,ACK>` and only switch to
  real timestamps on subsequent segments; if those subsequent `TSval`s have bit
  31 set, modular comparison against `0` treats them as `< 0`, wedging the
  connection.
- **Alternatives considered:** Exempting `ts_recent == Timestamp::new(0)` in
  `check_paws`.
- **Trade-offs and rationale:** `netstack3_tcp` already treats `0` as a normal
  modular timestamp value in `TimestampValueState::rtt_sample`. Exempting `0`
  works around non-compliant peers at the cost of a 1-tick PAWS blind spot every
  ~49.7 days when a 1 ms clock wraps through `0`.

### Linux deviation: Applying PAWS to `<RST>` in `TIME-WAIT` / `SYN-RCVD` within `TCP_PAWS_MSL`

- **Selected approach:** Do not adopt Linux's `<RST>` PAWS check; exempt `<RST>`
  from PAWS in all states per [RFC 7323 Section 5.2].
- **Linux behavior and rationale:** While Linux's `tcp_validate_incoming`
  exempts `<RST>` from PAWS in established states, `tcp_timewait_state_process`
  and `tcp_check_req` (`net/ipv4/tcp_minisocks.c`) call `tcp_paws_reject(opt,
  th->rst)`, rejecting stale `<RST>` segments if `TS.Recent` was updated within
  `TCP_PAWS_MSL` (60 s). Linux's comment argues this guards against old
  duplicate `<RST>` segments assassinating `TIME-WAIT` / `SYN-RCVD` sockets
  while still allowing half-open cleanup after 60 s if a peer reboots.
- **Alternatives considered:** Rejecting stale `<RST>` segments in `TimeWait`
  and `SynRcvd` within 60 s.
- **Trade-offs and rationale:** [RFC 7323 Section 5.2] explicitly states that
  received `<RST>` segments **MUST NOT** be subjected to PAWS verification of
  `SEG.TSval`. Moreover, IxANVL `TCP-HIGHPERF:5.21` (currently passing for IPv4
  and IPv6) explicitly verifies that an `<RST>` with an old `TSval` is accepted
  across synchronized states.

### Linux deviation: `SYN-SENT` `TSecr` validation (`PAWSActive`)

- **Selected approach:** Do not adopt Linux's `SYN-SENT` `TSecr` rejection; do
  not run PAWS in `SynSent` per [RFC 7323 Section 5.2] and Section 5.3.
- **Linux behavior and rationale:** In `net/ipv4/tcp_input.c`
  (`tcp_rcv_synsent_state_process`), if an incoming ACK-bearing segment in
  `SYN-SENT` carries a non-zero `TSecr` outside `[retrans_stamp, now_tsval]`,
  Linux increments `LINUX_MIB_PAWSACTIVEREJECTED` and responds with `<RST>`.
  This defends active opens against stale or spoofed `<SYN,ACK>` / `<RST>`
  segments from prior incarnations that happen to match `ISS + 1`.
- **Alternatives considered:** Validating `SEG.TSecr` in `SynSent::on_segment`
  and rejecting mismatches with `<RST>`.
- **Trade-offs and rationale:** [RFC 7323 Section 5.2] and [RFC 7323 Appendix D]
  scope PAWS strictly to synchronized states (`SYN-RECEIVED` and later), and
  rejecting `<SYN,ACK>`s on `TSecr` risks breaking peers with non-compliant
  handshake `TSecr` handling. Netstack3 already bounds `TSecr` for RTT
  estimation in `TimestampValueState::rtt_sample()`.

### Diagnostics / Inspect counter structure

- **Selected approach:** Add a single `paws_rejected: C` field to
  `TcpCountersWithSocketInner` (`core/tcp/src/counters.rs`), exposed in Inspect
  as `Counters/TCP/{V4,V6}/Rx/Errors/PawsRejected` (stack-wide) and
  `Sockets/<socket>/Counters/Rx/Errors/PawsRejected` (per-socket).
- **Alternatives considered:** Splitting into `PawsActive` / `PawsEstab` (like
  Linux SNMP MIBs), placing under `Rx` instead of `Rx/Errors`, or omitting
  counters.
- **Trade-offs and rationale:** `Rx/Errors` already groups receive-path drop and
  error counters on `CombinedTcpCounters`. Tracking `paws_rejected` on
  `TcpCountersWithSocketInner` gives both per-socket and stack-wide visibility
  via the existing `TcpCountersRefs` mechanism without adding an unused
  `PawsActive` counter.

## Testing

PAWS correctness will be validated by:

- **Core inline unit tests (`netstack3-tcp-instrumented_test`):** Unit tests in
  `core/tcp/src/timestamp.rs`, `core/tcp/src/state.rs`, and
  `core/tcp/src/socket.rs` (`#[ip_test(I)]`) covering the PAWS check (including
  the 1-tick replay window, 32-bit wraparound, 2147-second idle invalidation,
  and missing-`TSopt` acceptance), precedence over `rst_on_new_data` and window
  checks across all synchronized states, `<RST>` exemption, `TIME-WAIT` reuse
  gating, and `paws_rejected` counter increments.
- **Inspect integration tests (`netstack-inspect-integration-test`):** Updating
  the expected TCP Inspect schema in
  `src/connectivity/network/tests/integration/inspect` for
  `Rx/Errors/PawsRejected`.
- **IxANVL `tcp_highperf` and `tcp_highperf_v6` conformance suites:** Updating
  `src/connectivity/network/testing/conformance/expectation/tcp_highperf.go` and
  `tcp_highperf_v6.go` to flip `{4, 17}` and `{5, 20}` from `Fail` to `Pass`
  (confirming `{5, 21}` remains `Pass`).

[RFC 4963]: https://datatracker.ietf.org/doc/html/rfc4963
[RFC 6191]: https://datatracker.ietf.org/doc/html/rfc6191
[RFC 7323 Appendix B]: https://datatracker.ietf.org/doc/html/rfc7323#appendix-B
[RFC 7323 Appendix D]: https://datatracker.ietf.org/doc/html/rfc7323#appendix-D
[RFC 7323 Section 3.2]: https://datatracker.ietf.org/doc/html/rfc7323#section-3.2
[RFC 7323 Section 4.3]: https://datatracker.ietf.org/doc/html/rfc7323#section-4.3
[RFC 7323 Section 5]: https://datatracker.ietf.org/doc/html/rfc7323#section-5
[RFC 7323 Section 5.2]: https://datatracker.ietf.org/doc/html/rfc7323#section-5.2
[RFC 7323 Section 5.3]: https://datatracker.ietf.org/doc/html/rfc7323#section-5.3
[RFC 7323 Section 5.4]: https://datatracker.ietf.org/doc/html/rfc7323#section-5.4
[RFC 7323 Section 5.5]: https://datatracker.ietf.org/doc/html/rfc7323#section-5.5
[RFC 7323 Section 5.7]: https://datatracker.ietf.org/doc/html/rfc7323#section-5.7
[RFC 7323 Section 5.8]: https://datatracker.ietf.org/doc/html/rfc7323#section-5.8
[RFC 7323 Section 7]: https://datatracker.ietf.org/doc/html/rfc7323#section-7
[RFC 9293]: https://datatracker.ietf.org/doc/html/rfc9293
